# `.cards/` — the owned-files mechanism

Every Kanban card declares the files it may touch in `.cards/<ID>.owns`
(one glob per line; `#` comments). The `owned-check` gate (run by
`cargo xtask gate card`) fails when any file changed vs `main` is outside
the card's declared globs.

Glob syntax: `/`-separated path segments; `*` matches within one segment,
`?` matches one character, a whole `**` segment matches any number of
segments (including zero).

Rules:
- `.cards/<owning-card>.owns` is exempt from its own owned-set by design
  (a file cannot list itself).
- `.cards/<other-card>.owns` is NOT owned by anyone: touching another
  card's file is a gate failure.
- A card that needs more files comments on the card and blocks
  (`needs-scope`) — it does not silently widen its own `.owns`.
