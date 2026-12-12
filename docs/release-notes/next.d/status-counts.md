## Fixes

### CLI and install

- Default `status` counts settled graphs by outcome and unreadable graphs together. It reads compact summaries published with checkpoints and counts older checkpoints without one separately. Use `status --all` for individual records and `provenant gc --dry-run` to preview retention. A deadline that interrupts the scan reports `STATUS_LISTING_PARTIAL`. (#4245)
- The status overview bounds its advisory stranded-work survey to 200 ms and warns when it cannot finish. (#4245)
- An unreadable attempt identifies its database and attempt ID. Session inventory continues past unreadable rows and returns a partial-page error after reporting other rows. (#4145)
- An out-of-range session inventory limit names the allowed range and cursor instead of reporting an invalid stored record. (#4148)
