# rexmate: notes for agents

One Rust binary, `src/main.rs`, with three roles:
- `rexmate`: launcher. Starts the hub, builds the 8x8 tab with one `rex api call session.new_window`, exits.
- `rexmate sq N SOCK` (x64): one square. Paints its colour as terminal cells and the piece (or a legal-move dot) as a Kitty-graphics image (SVG via `resvg`, cropped to the art's bounds). Reports clicks (`c`) and forwards keys. No game state. No dragging: Rex reports drag releases unreliably, so it was removed.
- `rexmate hub SOCK`: detached; owns the game (`shakmaty`). Sends each square a view line only when it changes (`Game::view`), plus the title (`t ...`), which every square sets as its terminal title. The tab is created without a label, because an explicit label hides the pane title in the tab bar.

Rex facts this relies on:
- A window holds at most 64 panes, floating layers included. So the hub has no pane, and there are no dialogs: `n` starts a new game at once (`u` brings the old one back), closing the tab quits, and the result shows on the board (toppled king) and in the title. Pop-ups were tried (centre squares, `float_block`, `zoom_block`) and dropped: each borrows a square and felt bolted on.
- A pane's first click may only focus it. Squares enable focus reports (`CSI ?1004h`); a focus-in with no press within 120 ms counts as a click.
- Squares run with `shell: none, login: false` (no wrapper: about 3 MB each). Closed tabs keep their processes about a minute (undo-close) before exiting.
- macOS drops SIGWINCH unless a handler is installed, even for `sigwait`.
- The tab bar shows the focused pane's terminal title, not the window label, and truncates it: keep titles short.

Rules:
- All chess rules from `shakmaty`; never hand-roll move logic. It encodes castling as king-takes-rook; `dest()` maps it to the g/c file.
- One file, event-driven, only changed squares repaint.
- Before handing off: `cargo fmt`, `cargo clippy` (no warnings), `cargo test`. Launch with `cargo run --release` from a Rex pane.
- Keep README.md short (setup + showcase); details live here.
