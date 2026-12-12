## Fixes
### CLI and install

- Source installs verify the candidate through the resolved source root, including when an ancestor is a symlink. The candidate still completes preflight before publication.
