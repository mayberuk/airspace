# airspace-host

- Cgroup writes and signals follow the Safety section of the root `AGENTS.md`. A pid alone does not
  identify a process, because it is reused.
- Scheduling and pressure tests use `airspace_host::fake`, not `LinuxHost`.
- Point `CgroupFs` at a temporary directory that stands for the cgroup tree. Stand in for
  `systemctl` with a scripted `UnitManager` or `Systemctl::with_program`.
- A test that starts a real process runs a tiny command such as `true` or `printf`.
