# bartboard

A small Rust CLI that reads BART's public GTFS-Realtime trip updates feed and opens a full-screen, orange-on-black terminal departure board. It can also plan a direct (no-transfer) journey between two stations using the static GTFS schedule.

## Departure board

```sh
cargo run -- EMBR
cargo run -- "Montgomery" --limit 20 --minutes 120
cargo run -- --codes 12TH
cargo run -- --plain EMBR
```

The station argument accepts BART station codes such as `EMBR`, or an unambiguous station name fragment such as `Embarcadero`. If no station is provided, the CLI shows the next departures across the feed.

Press `q`, `Esc`, or `Ctrl-C` to leave the full-screen board, or `R` to refresh immediately. The status line counts down to the next auto-refresh. Use `--plain` to print a one-shot table for scripts.

## Journey planner

Find the latest direct train that still gets you there in time:

```sh
# Latest train arriving at Powell by 14:00 next Wednesday
cargo run -- plan EMBR POWL --arrive-by 14:00 --day wednesday

# A specific date
cargo run -- plan Embarcadero "Daly City" --arrive-by 9:30am --date 2026-06-10

# Next direct departures today (no deadline)
cargo run -- plan EMBR MONT
```

Options:

- `--arrive-by <TIME>` — target arrival time (`14:00`, `2:00pm`, …). Without it, the next departures are shown.
- `--day <weekday>` — travel on the next occurrence of a weekday (`wednesday`, `wed`, …).
- `--date <YYYY-MM-DD>` — travel on a specific date (overrides `--day`).
- `--limit <N>` — number of options to show (default 5).
- `--no-live` — skip live GTFS-Realtime enrichment for today's trips.
- `--refresh-cache` — force a re-download of the static schedule.

The planner downloads BART's static GTFS schedule (`google_transit.zip`) and caches it for 24 hours under your OS cache directory. It resolves the active service for the target date (including holiday exceptions), finds trips that serve both stations in the right direction without a transfer, and — for journeys today — overlays live delay predictions from the realtime feed. After-midnight service (GTFS times past `24:00:00`) is handled in BART's Pacific timezone.

Only direct, same-train journeys are considered; trips requiring a transfer are not planned.

