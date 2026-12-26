use std::collections::BTreeMap;
use std::time::Duration;

use airspace_decl::ResourceDecl;
use airspace_model::JobId;
use airspace_provision::{
    Acquire, Hook, HookError, HookOutput, InstanceRecord, Pools, SetupResult, Teardown,
    instance_name, repo_slug,
};

const REPO: &str = "/work/app";
const IDLE_MS: u64 = 600_000;

fn pools() -> Pools {
    Pools::new(Duration::from_millis(IDLE_MS))
}

fn hook(pool: u32) -> Hook {
    Hook {
        setup: "create.sh {name}".into(),
        teardown: Some("drop.sh {name}".into()),
        pool,
    }
}

fn hook_without_teardown(pool: u32) -> Hook {
    Hook {
        teardown: None,
        ..hook(pool)
    }
}

fn job(id: &str) -> JobId {
    JobId(id.into())
}

fn ok(stdout: &str) -> HookOutput {
    HookOutput {
        exit_code: Some(0),
        stdout: stdout.into(),
    }
}

fn env(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

fn acquire(
    pools: &mut Pools,
    repo: &str,
    resource: &str,
    hook: &Hook,
    job: &JobId,
) -> Result<Acquire, HookError> {
    let (acquired, teardowns) = pools.acquire(repo, resource, hook, job, &BTreeMap::new())?;
    assert_eq!(teardowns, Vec::new());
    Ok(acquired)
}

fn needs_setup(acquire: Acquire) -> (String, String) {
    match acquire {
        Acquire::NeedsSetup { instance, setup } => (instance, setup),
        other => panic!("expected NeedsSetup, got {other:?}"),
    }
}

/// Acquires a fresh instance and finishes its setup with `stdout`.
fn lease(pools: &mut Pools, repo: &str, resource: &str, hook: &Hook, stdout: &str) -> String {
    let acquired = acquire(pools, repo, resource, hook, &job("j-lease")).unwrap();
    let (instance, _) = needs_setup(acquired);
    let result = pools.setup_finished(&instance, ok(stdout)).unwrap();
    assert!(matches!(result, SetupResult::Ready { .. }), "{result:?}");
    instance
}

fn teardown(instance: &str, command: &str) -> Teardown {
    Teardown {
        repo: REPO.into(),
        resource: "mysql".into(),
        instance: instance.into(),
        command: command.into(),
    }
}

#[test]
fn a_released_healthy_instance_is_handed_to_the_next_shard_with_its_env_and_no_setup() {
    let mut pools = pools();
    let hook = hook(4);
    let instance = lease(
        &mut pools,
        REPO,
        "mysql",
        &hook,
        "DB_URL=mysql://h/db\nDB_NAME=x\n",
    );
    assert_eq!(pools.release(&instance, true, 1_000), None);

    let next = acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap();
    assert_eq!(
        next,
        Acquire::Ready {
            instance: instance.clone(),
            env: env(&[("DB_URL", "mysql://h/db"), ("DB_NAME", "x")]),
        }
    );
    assert_eq!(pools.records().len(), 1);
}

fn gate_env(items: &[(&str, &str)]) -> BTreeMap<String, String> {
    items
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect()
}

/// Leases a fresh instance for a gate with `gate_env` and finishes its setup.
fn lease_under(
    pools: &mut Pools,
    hook: &Hook,
    gate_env: &BTreeMap<String, String>,
    stdout: &str,
) -> String {
    let (acquired, teardowns) = pools
        .acquire(REPO, "mysql", hook, &job("j-lease"), gate_env)
        .unwrap();
    assert_eq!(teardowns, Vec::new());
    let (instance, _) = needs_setup(acquired);
    pools.setup_finished(&instance, ok(stdout)).unwrap();
    instance
}

#[test]
fn gates_with_different_environments_keep_their_instances_while_the_pool_has_room() {
    let mut pools = pools();
    let hook = hook(2);
    let environments = [gate_env(&[("PATH", "/a")]), gate_env(&[("PATH", "/b")])];
    let instances: Vec<_> = environments
        .iter()
        .map(|env| {
            let instance = lease_under(&mut pools, &hook, env, "DSN=one\n");
            pools.release(&instance, true, 1_000);
            instance
        })
        .collect();

    for _ in 0..2 {
        for (env, instance) in environments.iter().zip(&instances) {
            let (acquired, teardowns) = pools
                .acquire(REPO, "mysql", &hook, &job("j-2"), env)
                .unwrap();
            assert!(
                matches!(&acquired, Acquire::Ready { instance: got, .. } if got == instance),
                "{acquired:?}"
            );
            assert_eq!(teardowns, Vec::new());
            pools.release(instance, true, 2_000);
        }
    }
}

#[test]
fn only_the_longest_idle_instances_of_other_environments_make_room_for_a_new_one() {
    let mut pools = pools();
    let hook = hook(4);
    let leased: Vec<_> = ["a", "b", "c", "d"]
        .map(|token| lease_under(&mut pools, &hook, &gate_env(&[("TOKEN", token)]), ""))
        .into();
    // The first one stays leased.
    for (instance, since) in leased[1..].iter().zip([3_000, 1_000, 2_000]) {
        pools.release(instance, true, since);
    }

    for (token, oldest) in [("e", &leased[2]), ("f", &leased[3]), ("g", &leased[1])] {
        let (acquired, teardowns) = pools
            .acquire(
                REPO,
                "mysql",
                &hook,
                &job("j-2"),
                &gate_env(&[("TOKEN", token)]),
            )
            .unwrap();
        needs_setup(acquired);
        assert_eq!(
            teardowns,
            [teardown(oldest, &format!("drop.sh {oldest}"))],
            "{token}"
        );
    }
    let (full, teardowns) = pools
        .acquire(
            REPO,
            "mysql",
            &hook,
            &job("j-3"),
            &gate_env(&[("TOKEN", "h")]),
        )
        .unwrap();
    assert_eq!((full, teardowns), (Acquire::Full, Vec::new()));

    assert_eq!(pools.records().len(), 7);
    for instance in &leased[1..] {
        pools.teardown_finished(instance);
    }
    assert_eq!(pools.records().len(), 4);
}

#[test]
fn a_pool_that_was_made_smaller_gives_up_as_many_idle_instances_as_it_takes() {
    let mut pools = pools();
    let leased = ["a", "b", "c"]
        .map(|token| lease_under(&mut pools, &hook(3), &gate_env(&[("TOKEN", token)]), ""));
    for (instance, since) in leased.iter().zip([1_000, 2_000, 3_000]) {
        pools.release(instance, true, since);
    }

    let (acquired, teardowns) = pools
        .acquire(
            REPO,
            "mysql",
            &hook(2),
            &job("j-2"),
            &gate_env(&[("TOKEN", "d")]),
        )
        .unwrap();
    needs_setup(acquired);
    let expected = [&leased[0], &leased[1]].map(|old| teardown(old, &format!("drop.sh {old}")));
    assert_eq!(teardowns, expected);
}

#[test]
fn an_idle_instance_is_reused_by_a_gate_with_the_same_environment() {
    let mut pools = pools();
    let hook = hook(4);
    let same = gate_env(&[("TOKEN", "a"), ("MODE", "fast")]);
    let first = lease_under(&mut pools, &hook, &same, "DSN=one\n");
    pools.release(&first, true, 1_000);

    let reordered = gate_env(&[("MODE", "fast"), ("TOKEN", "a")]);
    let (acquired, teardowns) = pools
        .acquire(REPO, "mysql", &hook, &job("j-2"), &reordered)
        .unwrap();
    assert_eq!(
        acquired,
        Acquire::Ready {
            instance: first,
            env: env(&[("DSN", "one")]),
        }
    );
    assert_eq!(teardowns, Vec::new());
}

#[test]
fn a_full_pool_of_idle_instances_from_another_gate_environment_is_not_full() {
    let mut pools = pools();
    let hook = hook(1);
    let first = lease_under(&mut pools, &hook, &gate_env(&[("TOKEN", "a")]), "DSN=one\n");
    pools.release(&first, true, 1_000);

    let (acquired, teardowns) = pools
        .acquire(
            REPO,
            "mysql",
            &hook,
            &job("j-2"),
            &gate_env(&[("TOKEN", "b")]),
        )
        .unwrap();
    let (second, _) = needs_setup(acquired);
    assert_ne!(second, first);
    assert_eq!(
        teardowns,
        vec![teardown(&first, &format!("drop.sh {first}"))]
    );

    let (third, no_teardowns) = pools
        .acquire(
            REPO,
            "mysql",
            &hook,
            &job("j-3"),
            &gate_env(&[("TOKEN", "b")]),
        )
        .unwrap();
    assert_eq!(third, Acquire::Full);
    assert_eq!(no_teardowns, Vec::new());
}

#[test]
fn a_busy_instance_of_another_gate_environment_is_left_alone_and_still_counts() {
    let mut pools = pools();
    let hook = hook(1);
    lease_under(&mut pools, &hook, &gate_env(&[("TOKEN", "a")]), "DSN=one\n");

    let (acquired, teardowns) = pools
        .acquire(
            REPO,
            "mysql",
            &hook,
            &job("j-2"),
            &gate_env(&[("TOKEN", "b")]),
        )
        .unwrap();
    assert_eq!(acquired, Acquire::Full);
    assert_eq!(teardowns, Vec::new());
}

#[test]
fn a_replaced_instance_without_a_teardown_hook_is_forgotten_at_once() {
    let mut pools = pools();
    let hook = hook_without_teardown(1);
    let first = lease_under(&mut pools, &hook, &gate_env(&[("TOKEN", "a")]), "");
    pools.release(&first, true, 1_000);

    let (acquired, teardowns) = pools
        .acquire(
            REPO,
            "mysql",
            &hook,
            &job("j-2"),
            &gate_env(&[("TOKEN", "b")]),
        )
        .unwrap();
    needs_setup(acquired);
    assert_eq!(teardowns, Vec::new());
    assert_eq!(pools.records().len(), 1);
}

#[test]
fn setup_is_rendered_with_the_instance_name_and_the_repo() {
    let mut pools = pools();
    let hook = Hook {
        setup: "create.sh {name} {repo}".into(),
        teardown: Some("drop.sh {name}".into()),
        pool: 1,
    };
    let (instance, setup) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    assert_eq!(setup, format!("create.sh {instance} /work/app"));
    assert_eq!(
        pools.records(),
        vec![InstanceRecord {
            repo: REPO.into(),
            resource: "mysql".into(),
            instance: instance.clone(),
            teardown: Some(format!("drop.sh {instance}")),
        }]
    );
}

#[test]
fn an_instance_is_not_shared_with_another_repo_or_resource() {
    let mut pools = pools();
    let hook = hook(4);
    let first = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    pools.release(&first, true, 0);

    let other_repo = acquire(&mut pools, "/work/other", "mysql", &hook, &job("j-2")).unwrap();
    assert!(
        matches!(other_repo, Acquire::NeedsSetup { .. }),
        "{other_repo:?}"
    );
    let other_resource = acquire(&mut pools, REPO, "redis", &hook, &job("j-3")).unwrap();
    assert!(
        matches!(other_resource, Acquire::NeedsSetup { .. }),
        "{other_resource:?}"
    );
}

#[test]
fn a_leased_instance_is_not_handed_to_a_second_shard() {
    let mut pools = pools();
    let hook = hook(2);
    let first = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    let (second, _) = needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap());
    assert_ne!(first, second);
}

#[test]
fn a_full_pool_answers_full_and_a_release_makes_room() {
    let mut pools = pools();
    let hook = hook(2);
    let first = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    let second = lease(&mut pools, REPO, "mysql", &hook, "A=2\n");
    assert_ne!(first, second);
    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-3")).unwrap(),
        Acquire::Full
    );

    pools.release(&second, true, 5);
    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-3")).unwrap(),
        Acquire::Ready {
            instance: second,
            env: env(&[("A", "2")]),
        }
    );
}

#[test]
fn an_instance_still_in_setup_counts_against_the_pool() {
    let mut pools = pools();
    let hook = hook(1);
    needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap(),
        Acquire::Full
    );
}

#[test]
fn pool_sizes_are_counted_per_repo_and_resource() {
    let mut pools = pools();
    let hook = hook(1);
    lease(&mut pools, REPO, "mysql", &hook, "");
    let other_repo = acquire(&mut pools, "/work/other", "mysql", &hook, &job("j-2")).unwrap();
    assert!(
        matches!(other_repo, Acquire::NeedsSetup { .. }),
        "{other_repo:?}"
    );
    let other_resource = acquire(&mut pools, REPO, "redis", &hook, &job("j-3")).unwrap();
    assert!(
        matches!(other_resource, Acquire::NeedsSetup { .. }),
        "{other_resource:?}"
    );
}

#[test]
fn the_most_recently_idled_instance_is_reused_first() {
    let mut pools = pools();
    let hook = hook(3);
    let older = lease(&mut pools, REPO, "mysql", &hook, "N=older\n");
    let newer = lease(&mut pools, REPO, "mysql", &hook, "N=newer\n");
    pools.release(&newer, true, 10);
    pools.release(&older, true, 20);

    let next = acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap();
    assert_eq!(
        next,
        Acquire::Ready {
            instance: older,
            env: env(&[("N", "older")]),
        }
    );
}

#[test]
fn an_unhealthy_release_queues_teardown_and_the_instance_is_never_reused() {
    let mut pools = pools();
    let hook = hook(1);
    let instance = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    let queued = pools.release(&instance, false, 0);
    assert_eq!(
        queued,
        Some(teardown(&instance, &format!("drop.sh {instance}")))
    );

    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap(),
        Acquire::Full
    );
    pools.teardown_finished(&instance);
    let (replacement, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap());
    assert_eq!(replacement, instance);
}

#[test]
fn a_nonzero_setup_exit_marks_the_instance_broken_and_queues_teardown() {
    let mut pools = pools();
    let hook = hook(1);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let failed = HookOutput {
        exit_code: Some(3),
        stdout: "A=1\n".into(),
    };
    assert_eq!(
        pools.setup_finished(&instance, failed),
        Some(SetupResult::Failed {
            error: HookError::Failed { exit_code: Some(3) },
            teardown: Some(teardown(&instance, &format!("drop.sh {instance}"))),
        })
    );
    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap(),
        Acquire::Full
    );
}

#[test]
fn a_setup_timeout_is_a_failed_setup() {
    let mut pools = pools();
    let hook = hook(1);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let timed_out = HookOutput {
        exit_code: None,
        stdout: "A=1\n".into(),
    };
    let result = pools.setup_finished(&instance, timed_out);
    assert_eq!(
        result,
        Some(SetupResult::Failed {
            error: HookError::Failed { exit_code: None },
            teardown: Some(teardown(&instance, &format!("drop.sh {instance}"))),
        })
    );
}

#[test]
fn a_setup_that_prints_an_airspace_key_fails_even_when_it_exits_zero() {
    let mut pools = pools();
    let hook = hook(1);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let result = pools.setup_finished(&instance, ok("A=1\nAIRSPACE_NAME=x\n"));
    assert_eq!(
        result,
        Some(SetupResult::Failed {
            error: HookError::ReservedKey {
                line: 2,
                key: "AIRSPACE_NAME".into()
            },
            teardown: Some(teardown(&instance, &format!("drop.sh {instance}"))),
        })
    );
}

#[test]
fn malformed_setup_output_fails_the_setup() {
    let mut pools = pools();
    let hook = hook(1);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let result = pools.setup_finished(&instance, ok("no equals here\n"));
    assert!(
        matches!(
            result,
            Some(SetupResult::Failed {
                error: HookError::MissingEquals { line: 1 },
                teardown: Some(_)
            })
        ),
        "{result:?}"
    );
}

#[test]
fn a_failed_setup_without_a_teardown_hook_frees_its_slot_at_once() {
    let mut pools = pools();
    let hook = hook_without_teardown(1);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let failed = HookOutput {
        exit_code: Some(1),
        stdout: Vec::new(),
    };
    assert_eq!(
        pools.setup_finished(&instance, failed),
        Some(SetupResult::Failed {
            error: HookError::Failed { exit_code: Some(1) },
            teardown: None,
        })
    );
    assert_eq!(pools.records(), vec![]);
    let next = acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap();
    assert!(matches!(next, Acquire::NeedsSetup { .. }), "{next:?}");
}

#[test]
fn setup_finished_is_ignored_unless_the_instance_is_waiting_for_setup() {
    let mut pools = pools();
    let hook = hook(1);
    assert_eq!(pools.setup_finished("nope", ok("A=1\n")), None);

    let instance = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    let late_failure = HookOutput {
        exit_code: Some(1),
        stdout: Vec::new(),
    };
    assert_eq!(pools.setup_finished(&instance, late_failure), None);
    pools.release(&instance, true, 0);
    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap(),
        Acquire::Ready {
            instance,
            env: env(&[("A", "1")]),
        }
    );
}

#[test]
fn release_is_ignored_for_an_instance_that_is_not_leased() {
    let mut pools = pools();
    let hook = hook(1);
    assert_eq!(pools.release("nope", false, 0), None);

    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    assert_eq!(pools.release(&instance, false, 0), None);
    assert_eq!(pools.records().len(), 1);

    pools.setup_finished(&instance, ok("A=1\n"));
    pools.release(&instance, true, 0);
    assert_eq!(pools.release(&instance, false, 0), None);
    let next = acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap();
    assert!(matches!(next, Acquire::Ready { .. }), "{next:?}");
}

#[test]
fn an_idle_instance_expires_after_exactly_idle_teardown() {
    let mut pools = pools();
    let hook = hook(1);
    let instance = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    pools.release(&instance, true, 1_000);

    assert_eq!(pools.idle_expired(1_000 + IDLE_MS - 1), vec![]);
    assert_eq!(
        pools.idle_expired(1_000 + IDLE_MS),
        vec![teardown(&instance, &format!("drop.sh {instance}"))]
    );
    assert_eq!(pools.idle_expired(1_000 + IDLE_MS + 5), vec![]);
    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap(),
        Acquire::Full
    );
    pools.teardown_finished(&instance);
    let next = acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap();
    assert!(matches!(next, Acquire::NeedsSetup { .. }), "{next:?}");
}

#[test]
fn an_instance_in_use_never_expires_and_reuse_restarts_the_idle_clock() {
    let mut pools = pools();
    let hook = hook(1);
    let instance = lease(&mut pools, REPO, "mysql", &hook, "A=1\n");
    assert_eq!(pools.idle_expired(10 * IDLE_MS), vec![]);

    pools.release(&instance, true, 0);
    acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap();
    pools.release(&instance, true, IDLE_MS - 1);
    assert_eq!(pools.idle_expired(IDLE_MS), vec![]);
    assert_eq!(pools.idle_expired(2 * IDLE_MS - 1).len(), 1);
}

#[test]
fn only_the_expired_instances_are_torn_down() {
    let mut pools = pools();
    let hook = hook(2);
    let old = lease(&mut pools, REPO, "mysql", &hook, "");
    let young = lease(&mut pools, REPO, "mysql", &hook, "");
    pools.release(&old, true, 0);
    pools.release(&young, true, 500_000);

    let expired = pools.idle_expired(IDLE_MS);
    assert_eq!(expired, vec![teardown(&old, &format!("drop.sh {old}"))]);
}

#[test]
fn an_expired_instance_without_a_teardown_hook_is_forgotten_silently() {
    let mut pools = pools();
    let hook = hook_without_teardown(1);
    let instance = lease(&mut pools, REPO, "mysql", &hook, "");
    pools.release(&instance, true, 0);
    assert_eq!(pools.idle_expired(IDLE_MS), vec![]);
    assert_eq!(pools.records(), vec![]);
}

#[test]
fn instances_recorded_but_not_re_adopted_are_torn_down_after_a_restart() {
    let mut before = pools();
    let hook = hook(4);
    let idle = lease(&mut before, REPO, "mysql", &hook, "A=1\n");
    let busy = lease(&mut before, REPO, "mysql", &hook, "A=2\n");
    before.release(&idle, true, 0);
    let recorded = before.records();
    assert_eq!(recorded.len(), 2);

    let mut after = pools();
    let mut torn = after.orphans(&recorded);
    torn.sort_by(|a, b| a.instance.cmp(&b.instance));
    let mut expected = vec![
        teardown(&idle, &format!("drop.sh {idle}")),
        teardown(&busy, &format!("drop.sh {busy}")),
    ];
    expected.sort_by(|a, b| a.instance.cmp(&b.instance));
    assert_eq!(torn, expected);
}

#[test]
fn a_lease_adopted_after_restart_survives_orphan_cleanup_and_is_torn_down_on_release() {
    let mut before = pools();
    let hook = hook(2);
    let idle = lease(&mut before, REPO, "mysql", &hook, "");
    let busy = lease(&mut before, REPO, "mysql", &hook, "A=2\n");
    before.release(&idle, true, 0);
    let recorded = before.records();
    let busy_record = recorded
        .iter()
        .find(|record| record.instance == busy)
        .unwrap();

    let mut after = pools();
    let resumed_job = job("j-lease");
    after.adopt_busy(busy_record, resumed_job.clone());
    assert_eq!(
        after.orphans(&recorded),
        vec![teardown(&idle, &format!("drop.sh {idle}"))]
    );
    assert_eq!(after.leased_by(&resumed_job), vec![busy.clone()]);

    assert_eq!(
        after.release(&busy, true, 0),
        Some(teardown(&busy, &format!("drop.sh {busy}")))
    );
    assert_eq!(after.leased_by(&resumed_job), Vec::<String>::new());

    let next_job = job("j-next");
    assert_eq!(
        acquire(&mut after, REPO, "mysql", &hook, &next_job).unwrap(),
        Acquire::Full
    );
    after.teardown_finished(&busy);
    needs_setup(acquire(&mut after, REPO, "mysql", &hook, &next_job).unwrap());
}

#[test]
fn adopting_an_already_known_instance_keeps_its_original_lease() {
    let mut pools = pools();
    let name = instance_name(&repo_slug(REPO), "mysql", 0);
    let record = InstanceRecord {
        repo: REPO.into(),
        resource: "mysql".into(),
        teardown: Some(format!("drop.sh {name}")),
        instance: name.clone(),
    };
    let original_job = job("j-original");
    let duplicate_job = job("j-duplicate");

    pools.adopt_busy(&record, original_job.clone());
    pools.adopt_busy(&record, duplicate_job.clone());

    assert_eq!(pools.records(), vec![record]);
    assert_eq!(pools.leased_by(&original_job), vec![name]);
    assert_eq!(pools.leased_by(&duplicate_job), Vec::<String>::new());
}

#[test]
fn a_tracked_instance_is_not_an_orphan() {
    let mut pools = pools();
    let hook = hook(4);
    let tracked = lease(&mut pools, REPO, "mysql", &hook, "");
    let mut recorded = pools.records();
    recorded.push(InstanceRecord {
        repo: REPO.into(),
        resource: "mysql".into(),
        instance: "app_gone_mysql_0".into(),
        teardown: Some("drop.sh app_gone_mysql_0".into()),
    });
    assert_eq!(
        pools.orphans(&recorded),
        vec![teardown("app_gone_mysql_0", "drop.sh app_gone_mysql_0")]
    );
    assert!(
        pools
            .records()
            .iter()
            .any(|record| record.instance == tracked)
    );
}

#[test]
fn an_orphan_is_returned_once_and_its_name_stays_taken_until_its_teardown_finishes() {
    let mut pools = pools();
    let hook = hook(1);
    let name = instance_name(&repo_slug(REPO), "mysql", 0);
    let record = InstanceRecord {
        repo: REPO.into(),
        resource: "mysql".into(),
        instance: name.clone(),
        teardown: Some(format!("drop.sh {name}")),
    };
    let first = pools.orphans(std::slice::from_ref(&record));
    assert_eq!(first, vec![teardown(&name, &format!("drop.sh {name}"))]);
    assert_eq!(pools.orphans(std::slice::from_ref(&record)), vec![]);

    assert_eq!(
        acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap(),
        Acquire::Full
    );
    pools.teardown_finished(&name);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    assert_eq!(instance, name);
}

#[test]
fn a_new_instance_skips_the_name_of_an_orphan_still_being_torn_down() {
    let mut pools = pools();
    let hook = hook(2);
    let taken = instance_name(&repo_slug(REPO), "mysql", 0);
    pools.orphans(&[InstanceRecord {
        repo: REPO.into(),
        resource: "mysql".into(),
        instance: taken.clone(),
        teardown: Some("drop.sh x".into()),
    }]);
    let (instance, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    assert_eq!(instance, instance_name(&repo_slug(REPO), "mysql", 1));
}

#[test]
fn an_orphan_record_without_a_teardown_command_produces_no_teardown() {
    let mut pools = pools();
    let recorded = [InstanceRecord {
        repo: REPO.into(),
        resource: "mysql".into(),
        instance: "app_mysql_0".into(),
        teardown: None,
    }];
    assert_eq!(pools.orphans(&recorded), vec![]);
}

#[test]
fn no_records_means_no_orphans() {
    assert_eq!(pools().orphans(&[]), vec![]);
}

#[test]
fn leased_by_lists_the_instances_a_job_holds() {
    let mut pools = pools();
    let hook = hook(3);
    let (in_setup, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let (busy, _) = needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-2")).unwrap());
    pools.setup_finished(&busy, ok(""));
    let (released, _) =
        needs_setup(acquire(&mut pools, REPO, "mysql", &hook, &job("j-1")).unwrap());
    pools.setup_finished(&released, ok(""));
    pools.release(&released, true, 0);

    let mut held = pools.leased_by(&job("j-1"));
    held.sort();
    assert_eq!(held, vec![in_setup]);
    assert_eq!(pools.leased_by(&job("j-2")), vec![busy]);
    assert_eq!(pools.leased_by(&job("j-9")), Vec::<String>::new());
}

#[test]
fn a_template_with_a_placeholder_that_has_no_value_is_an_error_and_creates_nothing() {
    let mut pools = pools();
    let bad_setup = Hook {
        setup: "create.sh {threads}".into(),
        ..hook(1)
    };
    let error = acquire(&mut pools, REPO, "mysql", &bad_setup, &job("j-1")).unwrap_err();
    assert!(matches!(error, HookError::Template { .. }), "{error:?}");
    assert_eq!(pools.records(), vec![]);

    let bad_teardown = Hook {
        teardown: Some("drop.sh {shard}".into()),
        ..hook(1)
    };
    let error = acquire(&mut pools, REPO, "mysql", &bad_teardown, &job("j-1")).unwrap_err();
    assert!(matches!(error, HookError::Template { .. }), "{error:?}");
    assert_eq!(pools.records(), vec![]);
}

#[test]
fn only_a_hooked_declaration_makes_a_hook() {
    let hooked = ResourceDecl::Hooked {
        setup: "s {name}".into(),
        teardown: Some("t {name}".into()),
        pool: 3,
    };
    assert_eq!(
        Hook::from_decl(&hooked),
        Some(Hook {
            setup: "s {name}".into(),
            teardown: Some("t {name}".into()),
            pool: 3,
        })
    );
    assert_eq!(Hook::from_decl(&ResourceDecl::Ports { count: 4 }), None);
    assert_eq!(Hook::from_decl(&ResourceDecl::Capacity { limit: 2 }), None);
}

#[test]
fn instance_names_join_slug_resource_and_index_with_underscores() {
    assert_eq!(instance_name("app", "mysql", 0), "app_mysql_0");
    assert_eq!(instance_name("app", "mysql", 12), "app_mysql_12");
}

#[test]
fn instance_names_are_lowercased_and_every_other_character_becomes_an_underscore() {
    assert_eq!(
        instance_name("My.App", "e2e-ports", 1),
        "my_app_e2e_ports_1"
    );
    assert_eq!(instance_name("é-x", "db", 0), "__x_db_0");
}

#[test]
fn a_name_of_exactly_48_characters_is_kept_whole_and_one_more_is_shortened() {
    let slug = "a".repeat(20);
    let exact = instance_name(&slug, &"b".repeat(25), 0);
    assert_eq!(exact.len(), 48);
    assert_eq!(exact, format!("{slug}_{}_0", "b".repeat(25)));

    let over = instance_name(&slug, &"b".repeat(26), 0);
    assert_eq!(over.len(), 48);
    assert!(over.ends_with("_0"));
}

#[test]
fn long_names_stay_valid_distinct_and_stable() {
    let slug = "s".repeat(40);
    let a = instance_name(&slug, "mysql-primary", 3);
    let b = instance_name(&slug, "mysql-replica", 3);
    let c = instance_name(&slug, "mysql-primary", 4);
    for name in [&a, &b, &c] {
        assert!(name.len() <= 48, "{name}");
        assert!(
            name.bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
            "{name}"
        );
    }
    assert!(a.ends_with("_3") && c.ends_with("_4"));
    assert_ne!(a, b);
    assert_ne!(a, c);
    assert_eq!(a, instance_name(&slug, "mysql-primary", 3));
}

#[test]
fn the_longest_index_still_fits() {
    let name = instance_name(&"s".repeat(60), &"r".repeat(32), u32::MAX);
    assert!(name.len() <= 48, "{name}");
    assert!(name.ends_with("_4294967295"), "{name}");
}

#[test]
fn repo_slugs_separate_checkouts_with_the_same_base_name() {
    let one = repo_slug("/work/app");
    let two = repo_slug("/other/app");
    assert_ne!(one, two);
    assert!(one.starts_with("app_") && two.starts_with("app_"));
    assert_eq!(one, repo_slug("/work/app"));
}

#[test]
fn a_trailing_slash_changes_the_repo_slug() {
    assert_ne!(repo_slug("/work/app"), repo_slug("/work/app/"));
}

#[test]
fn repo_slugs_are_short_and_use_only_name_characters() {
    let slug = repo_slug("/home/Some User/My Very Long Repository Name-With.Dots 2");
    assert!(slug.len() <= 33, "{slug}");
    assert!(
        slug.bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "{slug}"
    );
    assert!(slug.starts_with("my_very_long_repository_"), "{slug}");
}

#[test]
fn pooled_instance_names_are_valid_and_stable_across_a_restart() {
    let hook = hook(1);
    let mut first = pools();
    let (before, _) = needs_setup(acquire(&mut first, REPO, "mysql", &hook, &job("j-1")).unwrap());
    let mut second = pools();
    let (after, _) = needs_setup(acquire(&mut second, REPO, "mysql", &hook, &job("j-1")).unwrap());
    assert_eq!(before, after);
    assert!(before.len() <= 48);
    assert!(
        before
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
        "{before}"
    );
}

fn record(instance: &str, teardown: Option<&str>) -> InstanceRecord {
    InstanceRecord {
        repo: REPO.into(),
        resource: "mysql".into(),
        instance: instance.into(),
        teardown: teardown.map(str::to_owned),
    }
}

#[test]
fn an_instance_restored_as_ready_is_reused_with_its_exports_like_any_other() {
    let exports = env(&[("DB_URL", "mysql://h/db")]);
    let caller = gate_env(&[("HOME", "/homes/one")]);
    let hook = hook(1);
    let name = instance_name(&repo_slug(REPO), "mysql", 0);
    let ready = Acquire::Ready {
        instance: name.clone(),
        env: exports.clone(),
    };
    for holder in [None, Some(job("j-1"))] {
        let mut pools = pools();
        pools.adopt_ready(
            &record(&name, Some("drop")),
            holder.clone(),
            exports.clone(),
            caller.clone(),
            5_000,
        );
        if let Some(holder) = holder {
            assert_eq!(
                pools.exports_for(&holder, "mysql"),
                Some(exports.as_slice())
            );
            assert_eq!(pools.exports_for(&holder, "redis"), None);
            assert_eq!(pools.exports_for(&job("j-2"), "mysql"), None);
            let refused = pools.acquire(REPO, "mysql", &hook, &job("j-2"), &caller);
            assert_eq!(refused.unwrap().0, Acquire::Full);
            assert_eq!(pools.release(&name, true, 5_000), None);
        }
        assert_eq!(pools.idle_expired(5_000 + IDLE_MS - 1), []);
        let next = pools.acquire(REPO, "mysql", &hook, &job("j-2"), &caller);
        assert_eq!(next.unwrap(), (ready.clone(), vec![]));
        pools.release(&name, true, 9_000);
        let expired = pools.idle_expired(9_000 + IDLE_MS);
        assert_eq!(expired, [teardown(&name, "drop")]);
    }
}

#[test]
fn a_restored_instance_is_not_given_to_another_environment() {
    let mut pools = pools();
    let name = instance_name(&repo_slug(REPO), "mysql", 0);
    let first = gate_env(&[("HOME", "/homes/one")]);
    pools.adopt_ready(&record(&name, Some("drop")), None, env(&[]), first, 0);
    let other = gate_env(&[("HOME", "/homes/two")]);
    let (acquired, teardowns) = pools
        .acquire(REPO, "mysql", &hook(1), &job("j-2"), &other)
        .unwrap();
    assert!(matches!(acquired, Acquire::NeedsSetup { .. }));
    assert_eq!(teardowns, [teardown(&name, "drop")]);
}

#[test]
fn a_setup_taken_over_ends_like_one_of_its_own_and_holds_its_place_until_then() {
    let name = instance_name(&repo_slug(REPO), "mysql", 0);
    let caller = gate_env(&[("HOME", "/homes/one")]);
    for (output, ready) in [(ok("A=1\n"), true), (ok("no equals"), false)] {
        let mut pools = pools();
        pools.adopt_setup(&record(&name, Some("drop")), job("j-1"), caller.clone());
        assert!(pools.is_live(&name));
        assert_eq!(pools.in_use(REPO, "mysql"), 1);
        assert_eq!(pools.exports_for(&job("j-1"), "mysql"), None);
        assert_eq!(pools.gate_env(&name), Some(&caller));
        let result = pools.setup_finished(&name, output).unwrap();
        if ready {
            let env = env(&[("A", "1")]);
            assert_eq!(result, SetupResult::Ready { env: env.clone() });
            assert_eq!(
                pools.exports_for(&job("j-1"), "mysql"),
                Some(env.as_slice())
            );
        } else {
            assert_eq!(
                result,
                SetupResult::Failed {
                    error: HookError::MissingEquals { line: 1 },
                    teardown: Some(teardown(&name, "drop")),
                }
            );
            assert!(!pools.is_live(&name));
            assert_eq!(pools.in_use(REPO, "mysql"), 1, "until it is torn down");
        }
    }
}

#[test]
fn only_an_instance_whose_setup_did_not_run_can_be_forgotten() {
    let mut pools = pools();
    let name = instance_name(&repo_slug(REPO), "mysql", 0);
    pools.adopt_setup(&record(&name, Some("drop")), job("j-1"), BTreeMap::new());
    pools.never_set_up(&name);
    assert!(!pools.contains(&name));

    let used = lease(&mut pools, REPO, "mysql", &hook(1), "A=1\n");
    pools.never_set_up(&used);
    assert!(pools.contains(&used));
}
