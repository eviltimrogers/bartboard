mod gtfs_rt;
mod planner;

use anyhow::{Context, Result, anyhow};
use chrono::{DateTime, Local, Utc};
use clap::{Parser, Subcommand};
use crossterm::{
    cursor::{Hide, MoveTo, Show},
    event::{self, Event, KeyCode, KeyModifiers},
    execute, queue,
    style::{Attribute, Color, Print, SetAttribute, SetBackgroundColor, SetForegroundColor},
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use gtfs_rt::{FeedMessage, StopScheduleRelationship, TripScheduleRelationship, TripUpdate};
use prost::Message;
use std::fmt::Write as _;
use std::io::{self, Stdout, Write as _};
use std::time::{Duration, Instant};

const BART_TRIP_UPDATES_URL: &str = "http://api.bart.gov/gtfsrt/tripupdate.aspx";
pub(crate) const BART_TRIP_UPDATES_URL_PUB: &str = BART_TRIP_UPDATES_URL;
const BOARD_ORANGE: Color = Color::Rgb {
    r: 255,
    g: 112,
    b: 24,
};

#[derive(Debug, Parser)]
#[command(
    name = "bartboard",
    about = "Show upcoming BART departures from the GTFS-Realtime trip updates feed.",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    #[command(flatten)]
    board: Args,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Plan a direct (no-transfer) journey between two stations.
    Plan(planner::PlanArgs),
}

#[derive(Debug, Parser)]
#[command(
    name = "bartboard",
    about = "Show upcoming BART departures from the GTFS-Realtime trip updates feed."
)]
struct Args {
    /// BART station code or station name fragment, e.g. EMBR, 12TH, Montgomery.
    station: Option<String>,

    /// Maximum number of departures to show.
    #[arg(short, long, default_value_t = 12)]
    limit: usize,

    /// Only show departures within this many minutes.
    #[arg(short, long, default_value_t = 90)]
    minutes: i64,

    /// GTFS-Realtime trip updates feed URL.
    #[arg(long, default_value = BART_TRIP_UPDATES_URL)]
    feed_url: String,

    /// Show station codes instead of full station names.
    #[arg(long)]
    codes: bool,

    /// Refresh interval for the full-screen board.
    #[arg(short, long, default_value_t = 30)]
    refresh_seconds: u64,

    /// Print once as a plain table instead of opening the full-screen board.
    #[arg(long)]
    plain: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Departure {
    station_id: String,
    route_id: String,
    destination_id: String,
    departure_time: i64,
    delay_seconds: Option<i32>,
}

#[derive(Debug, Clone)]
struct BoardSnapshot {
    departures: Vec<Departure>,
    fetched_at: Option<DateTime<Local>>,
    feed_timestamp: Option<i64>,
    error: Option<String>,
}

#[derive(Debug)]
struct DisplayRow {
    primary: String,
    minutes: String,
    detail: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(Command::Plan(plan_args)) = &cli.command {
        return planner::run_plan(plan_args);
    }

    let args = cli.board;

    if args.limit == 0 {
        return Err(anyhow!("--limit must be greater than zero"));
    }

    if args.minutes <= 0 {
        return Err(anyhow!("--minutes must be greater than zero"));
    }

    if args.refresh_seconds == 0 {
        return Err(anyhow!("--refresh-seconds must be greater than zero"));
    }

    let station_filter = args
        .station
        .as_deref()
        .map(resolve_station)
        .transpose()
        .context("could not resolve station")?;

    if args.plain {
        print_plain_board(&args, station_filter.as_deref())?;
        return Ok(());
    }

    run_terminal_board(&args, station_filter)
}

fn print_plain_board(args: &Args, station_filter: Option<&str>) -> Result<()> {
    let board = load_board(args, station_filter)?;

    if board.departures.is_empty() {
        let scope = station_filter.map(display_station).unwrap_or("any station");
        println!("No upcoming BART departures found for {scope}.");
        return Ok(());
    }

    println!(
        "{}",
        format_board(&board.departures, station_filter.is_none(), args.codes)
    );

    Ok(())
}

fn load_board(args: &Args, station_filter: Option<&str>) -> Result<BoardSnapshot> {
    let feed = fetch_trip_updates(&args.feed_url)?;
    let feed_timestamp = feed
        .header
        .as_ref()
        .and_then(|header| header.timestamp)
        .and_then(|timestamp| i64::try_from(timestamp).ok());
    let mut departures = collect_departures(&feed, station_filter);
    departures.sort_by_key(|departure| departure.departure_time);

    let now = Utc::now().timestamp();
    let latest = now + args.minutes * 60;
    let departures: Vec<_> = departures
        .into_iter()
        .filter(|departure| departure.departure_time >= now - 60)
        .filter(|departure| departure.departure_time <= latest)
        .take(args.limit)
        .collect();

    Ok(BoardSnapshot {
        departures,
        fetched_at: Some(Local::now()),
        feed_timestamp,
        error: None,
    })
}

fn run_terminal_board(args: &Args, station_filter: Option<String>) -> Result<()> {
    terminal::enable_raw_mode().context("failed to enable terminal raw mode")?;

    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, Hide).context("failed to enter terminal screen")?;

    let result = run_terminal_loop(&mut stdout, args, station_filter.as_deref());

    let cleanup_result = execute!(stdout, Show, LeaveAlternateScreen)
        .and_then(|_| terminal::disable_raw_mode())
        .context("failed to restore terminal");

    result.and(cleanup_result)
}

fn run_terminal_loop(stdout: &mut Stdout, args: &Args, station_filter: Option<&str>) -> Result<()> {
    let refresh_interval = Duration::from_secs(args.refresh_seconds);
    let mut board = refresh_board(args, station_filter, None);
    let mut last_refresh = Instant::now();

    loop {
        draw_terminal_board(
            stdout,
            args,
            station_filter,
            &board,
            last_refresh,
            refresh_interval,
        )
        .context("failed to draw terminal board")?;

        if event::poll(Duration::from_millis(250)).context("failed to poll terminal input")? {
            match event::read().context("failed to read terminal input")? {
                Event::Key(key)
                    if key.code == KeyCode::Char('q')
                        || key.code == KeyCode::Esc
                        || (key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL)) =>
                {
                    break;
                }
                Event::Key(key) if matches!(key.code, KeyCode::Char('r') | KeyCode::Char('R')) => {
                    board = refresh_board(args, station_filter, Some(&board));
                    last_refresh = Instant::now();
                }
                _ => {}
            }
        }

        if last_refresh.elapsed() >= refresh_interval {
            board = refresh_board(args, station_filter, Some(&board));
            last_refresh = Instant::now();
        }
    }

    Ok(())
}

fn refresh_board(
    args: &Args,
    station_filter: Option<&str>,
    previous: Option<&BoardSnapshot>,
) -> BoardSnapshot {
    match load_board(args, station_filter) {
        Ok(board) => board,
        Err(error) => BoardSnapshot {
            departures: previous
                .map(|snapshot| snapshot.departures.clone())
                .unwrap_or_default(),
            fetched_at: previous.and_then(|snapshot| snapshot.fetched_at),
            feed_timestamp: previous.and_then(|snapshot| snapshot.feed_timestamp),
            error: Some(format!("{error:#}")),
        },
    }
}

fn draw_terminal_board(
    stdout: &mut Stdout,
    args: &Args,
    station_filter: Option<&str>,
    board: &BoardSnapshot,
    last_refresh: Instant,
    refresh_interval: Duration,
) -> Result<()> {
    let (width, height) = terminal::size().context("failed to read terminal size")?;
    let title = station_filter
        .map(|station| format!("BART {}", display_station(station)))
        .unwrap_or_else(|| "BART DEPARTURES".to_owned());
    let rows = build_display_rows(&board.departures, station_filter.is_none(), args.codes);

    queue!(
        stdout,
        SetBackgroundColor(Color::Black),
        SetForegroundColor(BOARD_ORANGE),
        Clear(ClearType::All),
        SetAttribute(Attribute::Bold)
    )?;
    fill_background(stdout, width, height)?;

    draw_centered(stdout, 1, width, &title)?;
    draw_centered(stdout, 2, width, "REAL TIME DEPARTURES")?;
    draw_rule(stdout, 4, width)?;

    if rows.is_empty() {
        let scope = station_filter.map(display_station).unwrap_or("ANY STATION");
        draw_centered(
            stdout,
            height.saturating_div(2),
            width,
            &format!("NO UPCOMING DEPARTURES FOR {}", scope.to_ascii_uppercase()),
        )?;
    } else {
        draw_rows(stdout, width, height, &rows)?;
    }

    draw_rule(stdout, height.saturating_sub(3), width)?;
    draw_status(
        stdout,
        height.saturating_sub(2),
        width,
        board,
        refresh_interval,
        last_refresh,
    )?;

    queue!(stdout, SetAttribute(Attribute::Reset))?;
    stdout.flush()?;

    Ok(())
}

fn fill_background(stdout: &mut Stdout, width: u16, height: u16) -> Result<()> {
    let line = " ".repeat(width as usize);

    for y in 0..height {
        queue!(stdout, MoveTo(0, y), Print(&line))?;
    }

    Ok(())
}

fn build_display_rows(
    departures: &[Departure],
    include_station: bool,
    codes: bool,
) -> Vec<DisplayRow> {
    let mut rows: Vec<DisplayRow> = Vec::new();

    for departure in departures {
        let destination = format_station(&departure.destination_id, codes);
        let primary = if include_station {
            format!(
                "{} TO {}",
                format_station(&departure.station_id, codes),
                destination
            )
        } else {
            destination
        };

        if let Some(row) = rows.iter_mut().find(|row| row.primary == primary) {
            if row.minutes.split(", ").count() < 3 {
                row.minutes.push_str(", ");
                row.minutes
                    .push_str(&format_board_minutes(departure.departure_time));
            }
            continue;
        }

        rows.push(DisplayRow {
            primary,
            minutes: format_board_minutes(departure.departure_time),
            detail: format!(
                "{}  {}",
                format_time(departure.departure_time).to_ascii_uppercase(),
                format_delay(departure.delay_seconds).to_ascii_uppercase()
            ),
        });
    }

    rows
}

fn draw_rows(stdout: &mut Stdout, width: u16, height: u16, rows: &[DisplayRow]) -> Result<()> {
    let mut y = 6;
    let max_y = height.saturating_sub(4);

    for row in rows {
        if y + 1 >= max_y {
            break;
        }

        let minutes_width = row.minutes.len().min(width.saturating_sub(4) as usize);
        let primary_width = (width.saturating_sub(6) as usize).saturating_sub(minutes_width);
        let primary = truncate(&row.primary.to_ascii_uppercase(), primary_width);
        let minutes = truncate(&row.minutes, minutes_width);
        let padding = width
            .saturating_sub(4)
            .saturating_sub(primary.len() as u16)
            .saturating_sub(minutes.len() as u16) as usize;

        queue!(
            stdout,
            MoveTo(2, y),
            SetAttribute(Attribute::Bold),
            Print(primary),
            Print(" ".repeat(padding)),
            Print(minutes),
            MoveTo(2, y + 1),
            SetAttribute(Attribute::NormalIntensity),
            Print(truncate(&row.detail, width.saturating_sub(4) as usize))
        )?;

        y += 3;
    }

    Ok(())
}

fn draw_centered(stdout: &mut Stdout, y: u16, width: u16, text: &str) -> Result<()> {
    let text = truncate(&text.to_ascii_uppercase(), width as usize);
    let x = width.saturating_sub(text.len() as u16) / 2;

    queue!(stdout, MoveTo(x, y), Print(text))?;

    Ok(())
}

fn draw_rule(stdout: &mut Stdout, y: u16, width: u16) -> Result<()> {
    if width == 0 {
        return Ok(());
    }

    queue!(
        stdout,
        MoveTo(0, y),
        SetAttribute(Attribute::NormalIntensity),
        Print("-".repeat(width as usize)),
        SetAttribute(Attribute::Bold)
    )?;

    Ok(())
}

fn draw_status(
    stdout: &mut Stdout,
    y: u16,
    width: u16,
    board: &BoardSnapshot,
    refresh_interval: Duration,
    last_refresh: Instant,
) -> Result<()> {
    let remaining = refresh_interval.saturating_sub(last_refresh.elapsed());
    let countdown = format!(
        "REFRESH IN {:02}:{:02}",
        remaining.as_secs() / 60,
        remaining.as_secs() % 60
    );

    let mut status = match board.fetched_at {
        Some(fetched_at) => format!(
            "UPDATED {}  {}  R TO REFRESH  Q TO QUIT",
            fetched_at.format("%-I:%M:%S %P"),
            countdown
        ),
        None => format!("{}  R TO REFRESH  Q TO QUIT", countdown),
    };

    if let Some(feed_timestamp) = board.feed_timestamp {
        status.push_str("  FEED ");
        status.push_str(&format_time(feed_timestamp).to_ascii_uppercase());
    }

    if let Some(error) = &board.error {
        status.push_str("  ERROR ");
        status.push_str(error.lines().next().unwrap_or("UNKNOWN"));
    }

    queue!(
        stdout,
        MoveTo(1, y),
        SetAttribute(Attribute::NormalIntensity),
        Print(truncate(&status, width.saturating_sub(2) as usize)),
        SetAttribute(Attribute::Bold)
    )?;

    Ok(())
}

fn truncate(text: &str, max_width: usize) -> String {
    if text.len() <= max_width {
        return text.to_owned();
    }

    if max_width <= 1 {
        return text.chars().take(max_width).collect();
    }

    let mut truncated: String = text.chars().take(max_width - 1).collect();
    truncated.push('~');
    truncated
}

pub(crate) fn fetch_trip_updates(feed_url: &str) -> Result<FeedMessage> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .context("failed to build HTTP client")?;

    let bytes = client
        .get(feed_url)
        .send()
        .with_context(|| format!("failed to fetch {feed_url}"))?
        .error_for_status()
        .with_context(|| format!("BART feed returned an error for {feed_url}"))?
        .bytes()
        .context("failed to read BART feed response body")?;

    FeedMessage::decode(bytes.as_ref()).context("failed to decode GTFS-Realtime trip updates")
}

fn collect_departures(feed: &FeedMessage, station_filter: Option<&str>) -> Vec<Departure> {
    feed.entity
        .iter()
        .filter(|entity| entity.is_deleted != Some(true))
        .filter_map(|entity| entity.trip_update.as_ref())
        .filter(|trip_update| !trip_is_canceled(trip_update))
        .flat_map(|trip_update| departures_for_trip(trip_update, station_filter))
        .collect()
}

fn departures_for_trip(trip_update: &TripUpdate, station_filter: Option<&str>) -> Vec<Departure> {
    let route_id = trip_update
        .trip
        .as_ref()
        .and_then(|trip| trip.route_id.as_deref())
        .unwrap_or("?")
        .to_owned();

    let destination_id = trip_update
        .stop_time_update
        .iter()
        .rev()
        .find_map(|update| update.stop_id.as_deref())
        .map(station_code_for_stop)
        .unwrap_or_else(|| "?".to_owned());

    trip_update
        .stop_time_update
        .iter()
        .filter(|update| {
            update.schedule_relationship != Some(StopScheduleRelationship::Skipped as i32)
        })
        .filter(|update| {
            update.schedule_relationship != Some(StopScheduleRelationship::NoData as i32)
        })
        .filter_map(|update| {
            let station_id = station_code_for_stop(update.stop_id.as_deref()?);

            if let Some(filter) = station_filter {
                if !same_station(&station_id, filter) {
                    return None;
                }
            }

            let event = update.departure.as_ref().or(update.arrival.as_ref())?;
            let departure_time = event.time?;

            Some(Departure {
                station_id,
                route_id: route_id.clone(),
                destination_id: destination_id.clone(),
                departure_time,
                delay_seconds: event.delay,
            })
        })
        .collect()
}

fn trip_is_canceled(trip_update: &TripUpdate) -> bool {
    trip_update
        .trip
        .as_ref()
        .and_then(|trip| trip.schedule_relationship)
        == Some(TripScheduleRelationship::Canceled as i32)
}

fn format_board(departures: &[Departure], include_station: bool, codes: bool) -> String {
    let include_route = departures
        .iter()
        .any(|departure| departure.route_id.as_str() != "?");

    let rows: Vec<Vec<String>> = departures
        .iter()
        .map(|departure| {
            let mut row = Vec::new();
            if include_station {
                row.push(format_station(&departure.station_id, codes));
            }

            if include_route {
                row.push(format_route(&departure.route_id));
            }

            row.push(format_station(&departure.destination_id, codes));
            row.push(format_time(departure.departure_time));
            row.push(format_minutes_until(departure.departure_time));
            row.push(format_delay(departure.delay_seconds));
            row
        })
        .collect();

    let mut headers = Vec::new();
    if include_station {
        headers.push("Station");
    }
    if include_route {
        headers.push("Route");
    }
    headers.extend(["Destination", "Departure", "In", "Delay"]);

    format_table(&headers, &rows)
}

fn format_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|header| header.len()).collect();

    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.len());
        }
    }

    let mut output = String::new();
    write_row(&mut output, &widths, headers.iter().copied())
        .expect("writing to String cannot fail");
    let separator: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
    write_row(&mut output, &widths, separator.iter().map(String::as_str))
        .expect("writing to String cannot fail");

    for row in rows {
        write_row(&mut output, &widths, row.iter().map(String::as_str))
            .expect("writing to String cannot fail");
    }

    output
}

fn write_row<'a>(
    output: &mut String,
    widths: &[usize],
    cells: impl Iterator<Item = &'a str>,
) -> std::fmt::Result {
    for (index, cell) in cells.enumerate() {
        if index > 0 {
            output.push_str("  ");
        }
        write!(output, "{cell:<width$}", width = widths[index])?;
    }
    output.push('\n');
    Ok(())
}

pub(crate) fn resolve_station(input: &str) -> Result<String> {
    let normalized = normalize_station_id(input);
    let station_code = station_code_for_stop(&normalized);

    if station_name(&station_code).is_some() {
        return Ok(station_code);
    }

    let matches: Vec<_> = STATIONS
        .iter()
        .filter(|(id, name)| {
            id.eq_ignore_ascii_case(input) || name.to_lowercase().contains(&input.to_lowercase())
        })
        .collect();

    match matches.as_slice() {
        [] if input.trim().is_empty() => Err(anyhow!("station cannot be blank")),
        [] => Ok(normalized),
        [station] => Ok(station.0.to_owned()),
        _ => Err(anyhow!(
            "station '{input}' is ambiguous: {}",
            matches
                .iter()
                .map(|(id, name)| format!("{name} ({id})"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn same_station(stop_id: &str, station_id: &str) -> bool {
    station_code_for_stop(stop_id) == station_code_for_stop(station_id)
}

fn normalize_station_id(input: &str) -> String {
    input.trim().to_ascii_uppercase()
}

fn format_station(station_id: &str, codes: bool) -> String {
    if codes {
        station_code_for_stop(station_id)
    } else {
        display_station(station_id).to_owned()
    }
}

pub(crate) fn display_station(station_id: &str) -> &str {
    let station_code = station_code_for_stop(station_id);
    station_name(&station_code).unwrap_or(station_id)
}

fn station_name(station_id: &str) -> Option<&'static str> {
    STATIONS
        .iter()
        .find(|(id, _)| *id == station_id)
        .map(|(_, name)| *name)
}

pub(crate) fn station_code_for_stop(stop_id: &str) -> String {
    let normalized = normalize_station_id(stop_id);

    if station_name(&normalized).is_some() {
        return normalized;
    }

    STOP_STATIONS
        .iter()
        .find(|(stop, _)| *stop == normalized)
        .map(|(_, station)| (*station).to_owned())
        .unwrap_or(normalized)
}

pub(crate) fn format_route(route_id: &str) -> String {
    ROUTES
        .iter()
        .find(|(id, _)| *id == route_id)
        .map(|(_, name)| (*name).to_owned())
        .unwrap_or_else(|| route_id.to_owned())
}

fn format_time(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|time| {
            time.with_timezone(&Local)
                .format("%-I:%M %p")
                .to_string()
                .to_lowercase()
        })
        .unwrap_or_else(|| "?".to_owned())
}

fn format_minutes_until(timestamp: i64) -> String {
    let minutes = ((timestamp - Utc::now().timestamp()) as f64 / 60.0).ceil() as i64;

    match minutes {
        i64::MIN..=-1 => "now".to_owned(),
        0 => "now".to_owned(),
        1 => "1 min".to_owned(),
        _ => format!("{minutes} min"),
    }
}

fn format_board_minutes(timestamp: i64) -> String {
    let minutes = ((timestamp - Utc::now().timestamp()) as f64 / 60.0).ceil() as i64;

    match minutes {
        i64::MIN..=0 => "NOW".to_owned(),
        1 => "1 MIN".to_owned(),
        _ => format!("{minutes} MIN"),
    }
}

fn format_delay(delay_seconds: Option<i32>) -> String {
    match delay_seconds {
        Some(delay) if delay <= -60 => format!("{} min early", delay.abs() / 60),
        Some(delay) if delay < 60 => "on time".to_owned(),
        Some(delay) => format!("{} min late", delay / 60),
        None => "?".to_owned(),
    }
}

const STATIONS: &[(&str, &str)] = &[
    ("12TH", "12th St. Oakland City Center"),
    ("16TH", "16th St. Mission"),
    ("19TH", "19th St. Oakland"),
    ("24TH", "24th St. Mission"),
    ("ANTC", "Antioch"),
    ("ASHB", "Ashby"),
    ("BALB", "Balboa Park"),
    ("BAYF", "Bay Fair"),
    ("BERY", "Berryessa/North San Jose"),
    ("CAST", "Castro Valley"),
    ("CIVC", "Civic Center/UN Plaza"),
    ("COLS", "Coliseum"),
    ("COLM", "Colma"),
    ("CONC", "Concord"),
    ("DALY", "Daly City"),
    ("DBRK", "Downtown Berkeley"),
    ("DELN", "El Cerrito del Norte"),
    ("DUBL", "Dublin/Pleasanton"),
    ("EMBR", "Embarcadero"),
    ("FRMT", "Fremont"),
    ("FTVL", "Fruitvale"),
    ("GLEN", "Glen Park"),
    ("HAYW", "Hayward"),
    ("LAFY", "Lafayette"),
    ("LAKE", "Lake Merritt"),
    ("MCAR", "MacArthur"),
    ("MLBR", "Millbrae"),
    ("MLPT", "Milpitas"),
    ("MONT", "Montgomery St."),
    ("NBRK", "North Berkeley"),
    ("NCON", "North Concord/Martinez"),
    ("OAKL", "Oakland International Airport"),
    ("ORIN", "Orinda"),
    ("PCTR", "Pittsburg Center"),
    ("PHIL", "Pleasant Hill/Contra Costa Centre"),
    ("PITT", "Pittsburg/Bay Point"),
    ("PLZA", "El Cerrito Plaza"),
    ("POWL", "Powell St."),
    ("RICH", "Richmond"),
    ("ROCK", "Rockridge"),
    ("SANL", "San Leandro"),
    ("SBRN", "San Bruno"),
    ("SFIA", "San Francisco International Airport"),
    ("SHAY", "South Hayward"),
    ("SSAN", "South San Francisco"),
    ("UCTY", "Union City"),
    ("WARM", "Warm Springs/South Fremont"),
    ("WCRK", "Walnut Creek"),
    ("WDUB", "West Dublin/Pleasanton"),
    ("WOAK", "West Oakland"),
];

const STOP_STATIONS: &[(&str, &str)] = &[
    ("A10-1", "LAKE"),
    ("A10-2", "LAKE"),
    ("A20-1", "FTVL"),
    ("A20-2", "FTVL"),
    ("A30-1", "COLS"),
    ("A30-2", "COLS"),
    ("A40-1", "SANL"),
    ("A40-2", "SANL"),
    ("A50-1", "BAYF"),
    ("A50-2", "BAYF"),
    ("A60-1", "HAYW"),
    ("A60-2", "HAYW"),
    ("A70-1", "SHAY"),
    ("A70-2", "SHAY"),
    ("A80-1", "UCTY"),
    ("A80-2", "UCTY"),
    ("A90-1", "FRMT"),
    ("A90-2", "FRMT"),
    ("C10-1", "ROCK"),
    ("C10-2", "ROCK"),
    ("C20-1", "ORIN"),
    ("C20-2", "ORIN"),
    ("C30-1", "LAFY"),
    ("C30-2", "LAFY"),
    ("C40-1", "WCRK"),
    ("C40-2", "WCRK"),
    ("C50-1", "PHIL"),
    ("C50-2", "PHIL"),
    ("C60-1", "CONC"),
    ("C60-2", "CONC"),
    ("C70-1", "NCON"),
    ("C70-2", "NCON"),
    ("C80-1", "PITT"),
    ("C80-2", "PITT"),
    ("E20-1", "PCTR"),
    ("E20-2", "PCTR"),
    ("E30-1", "ANTC"),
    ("E30-2", "ANTC"),
    ("H10", "COLS"),
    ("H40", "OAKL"),
    ("K10-1", "12TH"),
    ("K10-2", "12TH"),
    ("K10-3", "12TH"),
    ("K20-1", "19TH"),
    ("K20-2", "19TH"),
    ("K20-3", "19TH"),
    ("K30-1", "MCAR"),
    ("K30-2", "MCAR"),
    ("K30-3", "MCAR"),
    ("K30-4", "MCAR"),
    ("L10-1", "CAST"),
    ("L10-2", "CAST"),
    ("L20-1", "WDUB"),
    ("L20-2", "WDUB"),
    ("L30-1", "DUBL"),
    ("L30-2", "DUBL"),
    ("M10-1", "WOAK"),
    ("M10-2", "WOAK"),
    ("M16-1", "EMBR"),
    ("M16-2", "EMBR"),
    ("M20-1", "MONT"),
    ("M20-2", "MONT"),
    ("M30-1", "POWL"),
    ("M30-2", "POWL"),
    ("M40-1", "CIVC"),
    ("M40-2", "CIVC"),
    ("M50-1", "16TH"),
    ("M50-2", "16TH"),
    ("M60-1", "24TH"),
    ("M60-2", "24TH"),
    ("M70-1", "GLEN"),
    ("M70-2", "GLEN"),
    ("M80-1", "BALB"),
    ("M80-2", "BALB"),
    ("M90-1", "DALY"),
    ("M90-2", "DALY"),
    ("M90-3", "DALY"),
    ("R10-1", "ASHB"),
    ("R10-2", "ASHB"),
    ("R20-1", "DBRK"),
    ("R20-2", "DBRK"),
    ("R30-1", "NBRK"),
    ("R30-2", "NBRK"),
    ("R40-1", "PLZA"),
    ("R40-2", "PLZA"),
    ("R50-1", "DELN"),
    ("R50-2", "DELN"),
    ("R60-1", "RICH"),
    ("R60-2", "RICH"),
    ("S20-1", "WARM"),
    ("S20-2", "WARM"),
    ("S40-1", "MLPT"),
    ("S40-2", "MLPT"),
    ("S50-1", "BERY"),
    ("S50-2", "BERY"),
    ("W10-1", "COLM"),
    ("W10-2", "COLM"),
    ("W20-1", "SSAN"),
    ("W20-2", "SSAN"),
    ("W30-1", "SBRN"),
    ("W30-2", "SBRN"),
    ("W40-3", "MLBR"),
    ("Y10-1", "SFIA"),
    ("Y10-2", "SFIA"),
    ("Y10-3", "SFIA"),
];

const ROUTES: &[(&str, &str)] = &[
    ("1", "Yellow-S"),
    ("2", "Yellow-N"),
    ("3", "Orange-N"),
    ("4", "Orange-S"),
    ("5", "Green-S"),
    ("6", "Green-N"),
    ("7", "Red-S"),
    ("8", "Red-N"),
    ("11", "Blue-S"),
    ("12", "Blue-N"),
    ("19", "Grey-N"),
    ("20", "Grey-S"),
    ("BB-A", "BridgeA"),
    ("BB-B", "BridgeB"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gtfs_rt::{FeedEntity, StopTimeEvent, StopTimeUpdate, TripDescriptor};

    #[test]
    fn resolves_station_name_fragments() {
        assert_eq!(resolve_station("embarcadero").unwrap(), "EMBR");
        assert_eq!(resolve_station("EMBR").unwrap(), "EMBR");
        assert_eq!(resolve_station("M16-1").unwrap(), "EMBR");
    }

    #[test]
    fn extracts_departures_for_station() {
        let feed = FeedMessage {
            header: None,
            entity: vec![FeedEntity {
                id: "1".to_owned(),
                is_deleted: None,
                trip_update: Some(TripUpdate {
                    trip: Some(TripDescriptor {
                        trip_id: Some("trip-1".to_owned()),
                        route_id: Some("YL-N".to_owned()),
                        direction_id: None,
                        start_time: None,
                        start_date: None,
                        schedule_relationship: None,
                    }),
                    stop_time_update: vec![
                        StopTimeUpdate {
                            stop_sequence: Some(1),
                            arrival: None,
                            departure: Some(StopTimeEvent {
                                delay: Some(120),
                                time: Some(1_800_000_000),
                                uncertainty: None,
                            }),
                            stop_id: Some("EMBR".to_owned()),
                            schedule_relationship: None,
                        },
                        StopTimeUpdate {
                            stop_sequence: Some(2),
                            arrival: None,
                            departure: Some(StopTimeEvent {
                                delay: Some(120),
                                time: Some(1_800_000_300),
                                uncertainty: None,
                            }),
                            stop_id: Some("PITT".to_owned()),
                            schedule_relationship: None,
                        },
                    ],
                    timestamp: None,
                    delay: None,
                }),
            }],
        };

        let departures = collect_departures(&feed, Some("EMBR"));

        assert_eq!(
            departures,
            vec![Departure {
                station_id: "EMBR".to_owned(),
                route_id: "YL-N".to_owned(),
                destination_id: "PITT".to_owned(),
                departure_time: 1_800_000_000,
                delay_seconds: Some(120),
            }]
        );
    }

    #[test]
    fn skips_canceled_trips() {
        let feed = FeedMessage {
            header: None,
            entity: vec![FeedEntity {
                id: "1".to_owned(),
                is_deleted: None,
                trip_update: Some(TripUpdate {
                    trip: Some(TripDescriptor {
                        trip_id: Some("trip-1".to_owned()),
                        route_id: None,
                        direction_id: None,
                        start_time: None,
                        start_date: None,
                        schedule_relationship: Some(TripScheduleRelationship::Canceled as i32),
                    }),
                    stop_time_update: vec![StopTimeUpdate {
                        stop_sequence: None,
                        arrival: None,
                        departure: Some(StopTimeEvent {
                            delay: None,
                            time: Some(1_800_000_000),
                            uncertainty: None,
                        }),
                        stop_id: Some("EMBR".to_owned()),
                        schedule_relationship: None,
                    }],
                    timestamp: None,
                    delay: None,
                }),
            }],
        };

        assert!(collect_departures(&feed, Some("EMBR")).is_empty());
    }
}
