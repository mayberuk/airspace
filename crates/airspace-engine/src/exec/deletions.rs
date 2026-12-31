//! Deletes finished jobs' temp folders off the scheduling thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::time::{Duration, Instant};

pub(super) const SLOW: Duration = Duration::from_millis(200);
const QUEUE: usize = 64;
/// Under the 45 s that Fedora's systemd gives a unit to stop, the shortest default we know of.
const DRAIN_LIMIT: Duration = Duration::from_secs(30);

type Remove = Arc<dyn Fn(&Path) + Send + Sync>;

pub(crate) struct Deletions {
    remove: Remove,
    worker: Option<Worker>,
    left: Arc<AtomicUsize>,
}

struct Worker {
    queue: SyncSender<PathBuf>,
    done: Receiver<()>,
}

impl Deletions {
    pub(crate) fn under(root: PathBuf) -> Self {
        Self::new(move |dir| super::remove_recorded_tmpdir(dir, &root))
    }

    fn new(remove: impl Fn(&Path) + Send + Sync + 'static) -> Self {
        Self {
            remove: Arc::new(remove),
            worker: None,
            left: Arc::default(),
        }
    }

    /// Deletes on this thread when the queue is full or there is no thread to take the folder.
    pub(super) fn delete(&mut self, dir: &Path) {
        if self.worker.is_none() {
            self.worker = self.start();
        }
        if let Some(worker) = &self.worker {
            self.left.fetch_add(1, Ordering::SeqCst);
            let Err(error) = worker.queue.try_send(dir.to_path_buf()) else {
                return;
            };
            self.left.fetch_sub(1, Ordering::SeqCst);
            if matches!(error, TrySendError::Disconnected(_)) {
                self.worker = None;
            }
        }
        (self.remove)(dir);
    }

    fn start(&self) -> Option<Worker> {
        let (queue, inbox) = mpsc::sync_channel::<PathBuf>(QUEUE);
        let (ended, done) = mpsc::channel();
        let remove = self.remove.clone();
        let left = self.left.clone();
        std::thread::Builder::new()
            .name("deletions".into())
            .spawn(move || {
                // Dropped when the thread ends, which is what a drain waits for.
                let _ended: mpsc::Sender<()> = ended;
                for dir in inbox {
                    let started = Instant::now();
                    remove(&dir);
                    left.fetch_sub(1, Ordering::SeqCst);
                    let took = started.elapsed();
                    if took > SLOW {
                        eprintln!(
                            "airspace: removing {} took {} ms",
                            dir.display(),
                            took.as_millis()
                        );
                    }
                }
            })
            .ok()?;
        Some(Worker { queue, done })
    }

    /// Waits for the queued folders and returns how many are still there after `limit`.
    fn drain(&mut self, limit: Duration) -> usize {
        let Some(Worker { queue, done }) = self.worker.take() else {
            return 0;
        };
        drop(queue);
        match done.recv_timeout(limit) {
            Err(RecvTimeoutError::Timeout) => self.left.load(Ordering::SeqCst),
            _ => 0,
        }
    }
}

impl Drop for Deletions {
    fn drop(&mut self) {
        let left = self.drain(DRAIN_LIMIT);
        if left > 0 {
            eprintln!("airspace: warning: stopped with {left} job temp folders not removed");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    use airspace_proto::Guard;

    use super::*;
    use crate::Engine;
    use crate::requests::sim_support::Sim;

    const ONE_STEP: &str = "version = 1\n[steps.unit]\nrun = 'unit'\n[gates]\ndefault = ['unit']\n";

    type Paths = Arc<Mutex<Vec<PathBuf>>>;

    /// A removal that holds the deletion thread until the sender is used or dropped. It says when
    /// the thread took a folder, and lets any other thread through.
    fn held() -> (Deletions, mpsc::Sender<()>, Receiver<()>, Paths) {
        let (release, gate) = mpsc::channel::<()>();
        let (entered, taken) = mpsc::channel();
        let gate = Mutex::new(gate);
        let inline = Arc::new(Mutex::new(Vec::new()));
        let seen = inline.clone();
        let deletions = Deletions::new(move |dir| {
            if std::thread::current().name() == Some("deletions") {
                let _ = entered.send(());
                let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(10));
            } else {
                seen.lock().unwrap().push(dir.to_path_buf());
            }
        });
        (deletions, release, taken, inline)
    }

    fn start_gate(sim: &Sim, engine: &mut Engine) -> (u32, PathBuf) {
        engine.submit_gate(sim.gate(Guard::Off)).unwrap();
        let before = sim.spawner.spawns().len();
        sim.tick(engine, 1);
        let spawns = sim.spawner.spawns();
        assert_eq!(spawns.len(), before + 1, "the job did not start");
        let spawn = spawns.last().unwrap();
        (spawn.pid, PathBuf::from(&spawn.env["TMPDIR"]))
    }

    #[test]
    fn a_blocked_deletion_does_not_delay_the_next_start() {
        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut engine = sim.open();
        let (release, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let removed = Arc::new(AtomicBool::new(false));
        let seen = removed.clone();
        let root = sim.temp.clone();
        engine.deletions = Deletions::new(move |dir| {
            let _ = gate.lock().unwrap().recv_timeout(Duration::from_secs(5));
            super::super::remove_recorded_tmpdir(dir, &root);
            seen.store(true, Ordering::SeqCst);
        });
        let (pid, tmpdir) = start_gate(&sim, &mut engine);

        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
        start_gate(&sim, &mut engine);

        assert!(!removed.load(Ordering::SeqCst));
        assert!(tmpdir.exists());
        release.send(()).unwrap();
        drop(engine);
        assert!(!tmpdir.exists());
    }

    #[test]
    fn a_full_queue_deletes_inline() {
        let (mut deletions, release, taken, inline) = held();
        deletions.delete(Path::new("held"));
        taken.recv_timeout(Duration::from_secs(10)).unwrap();
        for queued in 0..QUEUE {
            deletions.delete(Path::new(&queued.to_string()));
        }
        assert!(inline.lock().unwrap().is_empty());

        deletions.delete(Path::new("over"));
        assert_eq!(*inline.lock().unwrap(), [PathBuf::from("over")]);
        drop(release);
    }

    #[test]
    fn a_drain_past_its_limit_counts_the_folders_left() {
        let (mut deletions, release, taken, _) = held();
        deletions.delete(Path::new("held"));
        taken.recv_timeout(Duration::from_secs(10)).unwrap();
        deletions.delete(Path::new("queued"));

        assert_eq!(deletions.drain(Duration::from_millis(10)), 2);
        drop(release);
    }

    #[test]
    fn dropping_the_engine_drains_the_queue() {
        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut engine = sim.open();
        let root = sim.temp.clone();
        engine.deletions = Deletions::new(move |dir| {
            std::thread::sleep(Duration::from_millis(100));
            super::super::remove_recorded_tmpdir(dir, &root);
        });
        let (pid, tmpdir) = start_gate(&sim, &mut engine);
        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);

        drop(engine);
        assert!(!tmpdir.exists());
    }

    #[test]
    fn a_recorded_folder_that_is_not_a_job_folder_is_kept() {
        let sim = Sim::new("", None);
        sim.declaration(ONE_STEP);
        let mut engine = sim.open();
        let (pid, tmpdir) = start_gate(&sim, &mut engine);
        let kept = sim.dir.path().join("kept");
        fs::create_dir(&kept).unwrap();
        let job = engine.jobs.values().next().unwrap();
        let record = engine
            .run_dir(&job.spec.request)
            .join(format!("{}.launch.json", job.spec.id));
        let mut launch: serde_json::Value =
            serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        launch["tmpdir"] = kept.to_str().unwrap().into();
        fs::write(&record, serde_json::to_vec(&launch).unwrap()).unwrap();

        sim.finish(pid, 0);
        sim.tick(&mut engine, 1);
        drop(engine);

        assert!(kept.is_dir());
        fs::remove_dir_all(tmpdir).unwrap();
    }
}
