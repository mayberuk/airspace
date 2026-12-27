In the default record-only mode, airspace logs when it would make a job wait, pause new starts or stop a job to protect the machine's memory. Those actions require enforce mode.

When kernel limits are available, airspace adds a margin to a command's `--mem` size to set the cap for that job. The cap cannot exceed total memory minus what airspace reserves for the desktop. If airspace can't set a kernel limit, a command with `--mem` waits.

Jobs without a declared size have a ceiling of 60% of RAM by default. If the desktop reserve leaves a smaller positive amount, the ceiling drops to that amount. A gate step's `mem` guides scheduling and removes that ceiling. Its shards get a cap based on their estimate in enforce mode.

[Set memory limits and review pressure decisions](page:memory).
