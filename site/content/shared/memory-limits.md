By default, airspace makes a new job wait until memory allows it. It never stops or pauses running work to make room. Stopping jobs under memory pressure needs enforce mode.

When kernel limits are available, airspace adds a margin to a command's `--memory` size to set the cap for that job. The cap cannot exceed total memory minus what airspace keeps free. If airspace can't set a kernel limit, a command with `--memory` waits.

Jobs without a declared size have a ceiling of 60% of RAM by default. If the memory kept free leaves a smaller positive amount, the ceiling drops to that amount. A gate step's memory `request` guides scheduling and removes that ceiling. Its shards get a cap based on their estimate in enforce mode.

[Set memory limits and review pressure decisions](page:memory).
