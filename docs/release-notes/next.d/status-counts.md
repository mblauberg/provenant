Default status groups settled graphs by outcome and counts unreadable graphs
on one line. Use `status --all` for the individual graph records.

Unreadable attempt records identify their database and attempt ID in the
diagnostic, making intermittent inventory errors easier to investigate.
The session inventory continues past unreadable rows and returns a partial-page
error after reporting the other rows.
An out-of-range session stream limit now names the allowed range and cursor
instead of reporting an invalid stored record.
