/// The commit this build came from: a full hash, followed by `-dirty` when tracked files had
/// changes, or `unknown` without git.
pub const COMMIT: &str = env!("AIRSPACE_COMMIT");
