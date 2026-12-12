Default status groups settled graphs by outcome and counts unreadable graphs
on one line. The overview reads compact summaries published with checkpoints,
and counts older checkpoints without one separately. Use `status --all` for
the individual graph records and `provenant gc --dry-run` to preview retention.
If the listing deadline interrupts the scan, `STATUS_LISTING_PARTIAL` marks
the counts as incomplete.
The overview bounds its advisory stranded-work survey to 200 ms, reporting a
partial-survey warning when it cannot finish in that time.

Unreadable attempt records identify their database and attempt ID in the
diagnostic, making intermittent inventory errors easier to investigate.
The session inventory continues past unreadable rows and returns a partial-page
error after reporting the other rows.
An out-of-range session stream limit now names the allowed range and cursor
instead of reporting an invalid stored record.
