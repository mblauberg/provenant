## Fixes
### Lanes and settlement
- A writer or reader lane's private Git view now tells any tool that borrows the view's common Git directory as an object store where the lane's objects are. Before, that directory's object store was empty while its refs named objects kept elsewhere in the view, so a partial clone borrowing it could fetch the same missing object again and again until it had used every process the user may run. The sandbox denies lane writes to that file, and the scratch proof compares its bytes and still keeps the Git for anything else found in that directory.
