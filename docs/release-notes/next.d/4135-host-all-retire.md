## Features
### Hosts and peers
- `retire --host` now serves each selected host through the peer seam and folds the answers with the same host aggregate as `status`, `output`, `result`, `events` and `gc`; an unreachable peer warns and leaves the result partial. (#4135)
