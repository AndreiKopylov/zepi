# gpui (vendored)

Upstream: https://github.com/zed-industries/gpui
Rev: 72729192efec27c9f1072f5fba3c272dc38ee2fa (the git dep pinned by Zed v1.33.0)
Archive: gpui-7272919.tar.gz, sha256 865b06745d9042cc6339edb96810d4816266a76bb463a63b9dc4c0c3807c0ec3

Zed v1.33.0 moved gpui out of the zed workspace into this separate repository, so the
Windows fixes that used to live in `overlay/crates/gpui*` are carried here and wired in
through `[patch."https://github.com/zed-industries/gpui"]` in the overlay root Cargo.toml.

Local changes:
- crates/gpui/src/elements/list.rs: kept as the Zepi fork (scrollbar drag/anchor state
  machine, resize freeze, uniform-height reset). Upstream converged on the same
  reset_with_uniform_height API; its internal list refactor is not taken. A child autoscroll
  suspends tail following before the second layout so jumps from the bottom are honored.
- crates/gpui_windows/src/window.rs: three-way merged (base Zed v1.32.0, theirs this rev),
  clean merge, upstream Windows changes taken.

Reapply both after any gpui rev bump; the list fork needs a semantic port, not a copy.