## Fixes
### Git and safety
- A lane commit made through a private index now advances the checkout's own index when it still holds the old tree, so the next host commit cannot stage the lane's work as reversions; a host's staged changes are left alone and a refused advance warns. (#4202, #4159)
