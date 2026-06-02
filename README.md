# bartboard

A small Rust CLI that reads BART's public GTFS-Realtime trip updates feed and opens a full-screen, orange-on-black terminal departure board.

```sh
cargo run -- EMBR
cargo run -- "Montgomery" --limit 20 --minutes 120
cargo run -- --codes 12TH
cargo run -- --plain EMBR
```

The station argument accepts BART station codes such as `EMBR`, or an unambiguous station name fragment such as `Embarcadero`. If no station is provided, the CLI shows the next departures across the feed.

Press `q`, `Esc`, or `Ctrl-C` to leave the full-screen board. Use `--plain` to print a one-shot table for scripts.
