"""The pieces of the ecosystem comparison (`scripts/lint_ecosystem.py`, whose docstring explains the method).

- `model`     archive packages, Subjects, oracle rows and Diagnostics as plain data
- `progress`  stage logs and tqdm bars on stderr
- `udd`       the UDD mirror: package selection, pinned package lists, oracle snapshots
- `archive`   downloading and checking the archive files
- `tools`     running and timing debmagic and lintian, and parsing debmagic's output
- `compare`   judging one Subject's Tags against the oracle
- `report`    report.md, report.json and the agent work packets
"""
