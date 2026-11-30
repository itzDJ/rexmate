# rexmate

Chess where every square is its own [Rex](https://www.superlogical.com/rex) pane: one tab, 64 panes, real piece images.

![Scholar's mate in rexmate](demo.gif)

## Run

Needs Rex and Rust (`brew install rust`). From any Rex pane:

```sh
git clone https://github.com/itzDJ/rexmate.git
cd rexmate
cargo run --release
```

This opens a new `rexmate` tab.

## Play

Two players share one board.

- Click a piece, then click where it goes.
- `u` undoes a move (or brings back a game you left with `n`).
- `n` starts a new game.
- `Esc` deselects.
- The tab title shows the last move. Close the tab to quit.

## License

GPL-3.0, see [LICENSE](LICENSE).

- Piece art: cburnett by Colin M.L. Burnett (GPLv2+)
- Chess rules: [shakmaty](https://crates.io/crates/shakmaty) (GPL-3.0+)
