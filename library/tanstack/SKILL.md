---
name: tanstack
description: "Use for TanStack Query, Router, Table, Virtual, Form, Store, Pacer, Hotkeys, Charts and DB."
---

# TanStack ecosystem: judgement layer

This skill holds cross-library rules and pitfalls. API detail comes from the
installed versions, so confirm them first. Project conventions win over this file.

## Version-matched API first

Read the lockfile and installed declarations before using an API. Consult the
[version notes](references/releases-2026.md) and
[version-matched documentation](references/version-matched.md). Flag unrelated
migration sites for `deliver`.

## Where agents slip

- **Money is never optimistic.** Elsewhere show `variables` before editing the
  cache. See [mutations](references/mutations.md).
- **Status:** `isPending` means no data and no error yet, so a failed first fetch is
  not pending.
- **Freshness:** choose `staleTime` from the data; never disable focus refetching to
  hide a bad value. `static` observers do not refetch on invalidation.
- **Tracked results:** destructure only fields read; no rest-spread.
- **`skipToken`:** `refetch()` cannot run that query.

## Routing by library

- Imperative Query migration: [query methods](references/imperative-queries.md).
- Form and Store API migrations: [form](references/form.md) and [store](references/store.md).
- Router loaders with Query: [router integration](references/router.md).
- Tables and virtual rows: [table](references/table.md). Never ship
  `stockFeatures`. Server tables set the `manual*` options and hold state in
  the query key. Virtualise only hundreds of rendered rows.
- Debounce, throttle, queue: [pacer](references/pacer.md) (beta).
- File routes, router-plugin, Hotkeys and Devtools: load the Intent skills
  shipped with the installed packages (`router-core` children, `router-plugin`,
  `hotkeys-core`, `devtools-production`). Keep devtools dev-only and
  tree-shaken from production; check the bundle only if that lane may run the
  project's own build. Devtools packages need compatible versions, per their
  peer ranges.
- Collections and live queries: [db](references/db.md) (experimental).
  Charts: use version-matched docs; no reference here.

## Verification

Support cache freshness and invalidation claims with a request trace or a focused
component test. Table tests and the Query ESLint rules are in
[verification](references/verification.md).
