## Breaking changes

### Fabric

- `steer` and `chair message` use a new peer control frame. A peer on an older release refuses `steer` until upgraded, so upgrade every host together. A steer whose reply was lost across the upgrade may be delivered once more.
