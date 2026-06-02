//! Direct-connection (no-transfer) journey planner backed by the static GTFS
//! schedule, optionally enriched with live GTFS-Realtime predictions.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{
    DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use chrono_tz::Tz;
use clap::Args;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::time::Duration as StdDuration;

use crate::gtfs_rt::{FeedMessage, StopScheduleRelationship, TripScheduleRelationship};
use crate::{
    BART_TRIP_UPDATES_URL_PUB, display_station, fetch_trip_updates, format_route, resolve_station,
    station_code_for_stop,
};

const BART_GTFS_URL: &str = "https://www.bart.gov/dev/schedules/google_transit.zip";
const CACHE_MAX_AGE: StdDuration = StdDuration::from_secs(24 * 60 * 60);
const PACIFIC: Tz = chrono_tz::America::Los_Angeles;

#[derive(Debug, Args)]
pub struct PlanArgs {
    /// Origin station code or name fragment, e.g. EMBR or Embarcadero.
    from: String,

    /// Destination station code or name fragment, e.g. POWL or Powell.
    to: String,

    /// Arrive at the destination no later than this time (HH:MM, 24-hour, or e.g. 2:00pm).
    #[arg(short, long)]
    arrive_by: Option<String>,

    /// Travel on this date (YYYY-MM-DD). Overrides --day.
    #[arg(long)]
    date: Option<String>,

    /// Travel on the next occurrence of this weekday, e.g. wednesday or wed.
    #[arg(long)]
    day: Option<String>,

    /// Maximum number of journey options to show.
    #[arg(short, long, default_value_t = 5)]
    limit: usize,

    /// Do not enrich today's results with live GTFS-Realtime predictions.
    #[arg(long)]
    no_live: bool,

    /// Force a re-download of the static GTFS schedule even if the cache is fresh.
    #[arg(long)]
    refresh_cache: bool,

    /// Static GTFS schedule ZIP URL.
    #[arg(long, default_value = BART_GTFS_URL)]
    gtfs_url: String,

    /// GTFS-Realtime trip updates feed URL (used for live enrichment).
    #[arg(long, default_value = BART_TRIP_UPDATES_URL_PUB)]
    feed_url: String,
}

#[derive(Debug, Clone)]
struct Calendar {
    service_id: String,
    days: [bool; 7],
    start: NaiveDate,
    end: NaiveDate,
}

#[derive(Debug, Clone)]
struct TripInfo {
    route_id: String,
    service_id: String,
    headsign: String,
}

#[derive(Debug, Clone)]
struct StopTime {
    seq: i64,
    arrival: i64,
    departure: i64,
    station: String,
    pickup: u8,
    drop_off: u8,
}

#[derive(Debug)]
struct Schedule {
    calendars: Vec<Calendar>,
    added: HashMap<NaiveDate, HashSet<String>>,
    removed: HashMap<NaiveDate, HashSet<String>>,
    trips: HashMap<String, TripInfo>,
    stop_times: HashMap<String, Vec<StopTime>>,
}

#[derive(Debug, Clone)]
struct Candidate {
    trip_id: String,
    route_id: String,
    headsign: String,
    sched_arr: DateTime<Tz>,
    dep: DateTime<Tz>,
    arr: DateTime<Tz>,
    live: bool,
}

pub fn run_plan(args: &PlanArgs) -> Result<()> {
    if args.limit == 0 {
        bail!("--limit must be greater than zero");
    }

    let from = resolve_station(&args.from).context("could not resolve origin station")?;
    let to = resolve_station(&args.to).context("could not resolve destination station")?;
    if from == to {
        bail!("origin and destination are the same station");
    }

    let now = Utc::now().with_timezone(&PACIFIC);
    let today = now.date_naive();
    let target_date = resolve_target_date(args, today)?;

    let arrive_secs = args
        .arrive_by
        .as_deref()
        .map(parse_clock)
        .transpose()
        .context("could not parse --arrive-by")?;
    let deadline = arrive_secs.map(|secs| abs_dt(target_date, secs));

    // Lower bound on departure: now if planning today, otherwise the start of the
    // target day (after-midnight trips from the previous service date still count).
    let depart_after = if target_date == today {
        now
    } else {
        abs_dt(target_date, 0)
    };

    let schedule = load_schedule(args)?;

    let mut candidates = find_candidates(&schedule, &from, &to, target_date);

    let use_live = !args.no_live && target_date == today;
    if use_live && let Ok(feed) = fetch_trip_updates(&args.feed_url) {
        enrich_with_live(&mut candidates, &feed, &from, &to);
    }

    candidates.retain(|candidate| {
        candidate.dep >= depart_after && deadline.map(|d| candidate.arr <= d).unwrap_or(true)
    });

    if deadline.is_some() {
        candidates.sort_by(|a, b| b.arr.cmp(&a.arr).then(b.dep.cmp(&a.dep)));
    } else {
        candidates.sort_by(|a, b| a.dep.cmp(&b.dep).then(a.arr.cmp(&b.arr)));
    }
    candidates.truncate(args.limit);

    print_plan(
        args,
        &from,
        &to,
        target_date,
        deadline,
        use_live,
        &candidates,
    );
    Ok(())
}

fn print_plan(
    args: &PlanArgs,
    from: &str,
    to: &str,
    target_date: NaiveDate,
    deadline: Option<DateTime<Tz>>,
    used_live: bool,
    candidates: &[Candidate],
) {
    println!(
        "BART journey plan: {} -> {}",
        display_station(from),
        display_station(to)
    );

    let when = target_date.format("%a %-d %b %Y");
    match deadline {
        Some(d) => println!("Arrive by {when}, {} (Pacific)", format_dt(d)),
        None => println!("Departing {when} (Pacific)"),
    }

    if candidates.is_empty() {
        println!();
        println!(
            "No direct (no-transfer) journeys found for {} -> {} matching that request.",
            display_station(from),
            display_station(to)
        );
        if let Some(d) = deadline
            && d < Utc::now().with_timezone(&PACIFIC)
        {
            println!(
                "That arrival time has already passed; use --day <weekday> or --date YYYY-MM-DD."
            );
        }
        if args.arrive_by.is_none() {
            println!("Tip: pass --arrive-by HH:MM to target a specific arrival time.");
        }
        return;
    }

    let any_live = candidates.iter().any(|candidate| candidate.live);
    let mut headers = vec!["Depart", "Arrive", "Dur", "Line"];
    if any_live {
        headers.push("Live");
    }

    let rows: Vec<Vec<String>> = candidates
        .iter()
        .map(|candidate| {
            let mut row = vec![
                format_dt(candidate.dep),
                format_dt(candidate.arr),
                format_duration(candidate.arr - candidate.dep),
                format_line(&candidate.route_id, &candidate.headsign),
            ];
            if any_live {
                row.push(live_note(candidate));
            }
            row
        })
        .collect();

    println!();
    print!("{}", render_table(&headers, &rows));

    if used_live && any_live {
        println!();
        println!("Live predictions applied where available.");
    } else if used_live {
        println!();
        println!("No live data matched these trips; showing scheduled times.");
    }
}

fn live_note(candidate: &Candidate) -> String {
    if !candidate.live {
        return "schedule".to_owned();
    }

    let delta = (candidate.arr - candidate.sched_arr).num_minutes();
    match delta {
        d if d <= -1 => format!("{} min early", d.abs()),
        d if d >= 1 => format!("{d} min late"),
        _ => "on time".to_owned(),
    }
}

fn find_candidates(
    schedule: &Schedule,
    from: &str,
    to: &str,
    target_date: NaiveDate,
) -> Vec<Candidate> {
    let mut candidates = Vec::new();

    for service_date in [target_date - Duration::days(1), target_date] {
        let active = schedule.active_services(service_date);
        if active.is_empty() {
            continue;
        }

        for (trip_id, info) in &schedule.trips {
            if !active.contains(&info.service_id) {
                continue;
            }

            let Some(stops) = schedule.stop_times.get(trip_id) else {
                continue;
            };

            if let Some((dep_secs, arr_secs)) = direct_segment(stops, from, to) {
                candidates.push(Candidate {
                    trip_id: trip_id.clone(),
                    route_id: info.route_id.clone(),
                    headsign: info.headsign.clone(),
                    sched_arr: abs_dt(service_date, arr_secs),
                    dep: abs_dt(service_date, dep_secs),
                    arr: abs_dt(service_date, arr_secs),
                    live: false,
                });
            }
        }
    }

    candidates
}

/// Within a single trip, find the first boardable FROM stop followed by the first
/// alightable TO stop with a larger stop sequence. Returns (departure, arrival)
/// in seconds-of-service-day, or None if the trip does not serve the pair in order.
fn direct_segment(stops: &[StopTime], from: &str, to: &str) -> Option<(i64, i64)> {
    let from_stop = stops
        .iter()
        .filter(|stop| stop.station == from && stop.pickup != 1)
        .min_by_key(|stop| stop.seq)?;

    let to_stop = stops
        .iter()
        .filter(|stop| stop.station == to && stop.drop_off != 1 && stop.seq > from_stop.seq)
        .min_by_key(|stop| stop.seq)?;

    Some((from_stop.departure, to_stop.arrival))
}

fn enrich_with_live(candidates: &mut [Candidate], feed: &FeedMessage, from: &str, to: &str) {
    // Build trip_id -> per-station predicted epochs. RT trip ids match the static
    // schedule trip ids, so we can match candidates directly.
    let mut predictions: HashMap<&str, LivePrediction> = HashMap::new();

    for entity in &feed.entity {
        if entity.is_deleted == Some(true) {
            continue;
        }
        let Some(trip_update) = entity.trip_update.as_ref() else {
            continue;
        };
        let Some(trip_id) = trip_update.trip.as_ref().and_then(|t| t.trip_id.as_deref()) else {
            continue;
        };

        let canceled = trip_update
            .trip
            .as_ref()
            .and_then(|t| t.schedule_relationship)
            == Some(TripScheduleRelationship::Canceled as i32);

        let entry = predictions.entry(trip_id).or_default();
        entry.canceled |= canceled;

        for update in &trip_update.stop_time_update {
            if update.schedule_relationship == Some(StopScheduleRelationship::NoData as i32) {
                continue;
            }
            let Some(stop_id) = update.stop_id.as_deref() else {
                continue;
            };
            let station = station_code_for_stop(stop_id);
            if update.schedule_relationship == Some(StopScheduleRelationship::Skipped as i32) {
                entry.skipped.insert(station);
                continue;
            }
            let arrival = update.arrival.as_ref().and_then(|event| event.time);
            let departure = update.departure.as_ref().and_then(|event| event.time);
            entry.stops.insert(station, (arrival, departure));
        }
    }

    for candidate in candidates.iter_mut() {
        let Some(pred) = predictions.get(candidate.trip_id.as_str()) else {
            continue;
        };
        if pred.canceled || pred.skipped.contains(from) || pred.skipped.contains(to) {
            continue;
        }

        let dep_epoch = pred.stops.get(from).and_then(|(arr, dep)| dep.or(*arr));
        let arr_epoch = pred.stops.get(to).and_then(|(arr, dep)| arr.or(*dep));

        if let (Some(dep_epoch), Some(arr_epoch)) = (dep_epoch, arr_epoch) {
            // The same trip id can match two candidates on consecutive service
            // dates (~24h apart). A live prediction is a single real instant, so
            // only apply it to the candidate whose scheduled time it is near.
            if (dep_epoch - candidate.dep.timestamp()).abs() > 3 * 60 * 60 {
                continue;
            }
            if let (Some(dep), Some(arr)) = (epoch_dt(dep_epoch), epoch_dt(arr_epoch)) {
                candidate.dep = dep;
                candidate.arr = arr;
                candidate.live = true;
            }
        }
    }
}

#[derive(Default)]
struct LivePrediction {
    canceled: bool,
    skipped: HashSet<String>,
    stops: HashMap<String, (Option<i64>, Option<i64>)>,
}

impl Schedule {
    fn active_services(&self, date: NaiveDate) -> HashSet<String> {
        let weekday = date.weekday().num_days_from_monday() as usize;
        let mut active: HashSet<String> = self
            .calendars
            .iter()
            .filter(|cal| cal.days[weekday] && cal.start <= date && date <= cal.end)
            .map(|cal| cal.service_id.clone())
            .collect();

        if let Some(removed) = self.removed.get(&date) {
            for service_id in removed {
                active.remove(service_id);
            }
        }
        if let Some(added) = self.added.get(&date) {
            for service_id in added {
                active.insert(service_id.clone());
            }
        }

        active
    }
}

fn load_schedule(args: &PlanArgs) -> Result<Schedule> {
    let path = ensure_gtfs_cache(&args.gtfs_url, args.refresh_cache)?;
    let file = fs::File::open(&path)
        .with_context(|| format!("failed to open cached GTFS archive {}", path.display()))?;
    let mut archive =
        zip::ZipArchive::new(file).context("failed to read GTFS archive (corrupt download?)")?;

    let calendar_csv = read_entry(&mut archive, "calendar.txt")?;
    let calendar_dates_csv = read_entry(&mut archive, "calendar_dates.txt").unwrap_or_default();
    let trips_csv = read_entry(&mut archive, "trips.txt")?;
    let stop_times_csv = read_entry(&mut archive, "stop_times.txt")?;

    let calendars = parse_calendar(&calendar_csv)?;
    let (added, removed) = parse_calendar_dates(&calendar_dates_csv)?;
    let trips = parse_trips(&trips_csv)?;
    let stop_times = parse_stop_times(&stop_times_csv)?;

    Ok(Schedule {
        calendars,
        added,
        removed,
        trips,
        stop_times,
    })
}

fn ensure_gtfs_cache(url: &str, force_refresh: bool) -> Result<PathBuf> {
    let dir = dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("bartboard");
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create cache directory {}", dir.display()))?;
    let path = dir.join("google_transit.zip");

    let fresh = !force_refresh
        && path
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .map(|age| age < CACHE_MAX_AGE)
            .unwrap_or(false);

    if fresh {
        return Ok(path);
    }

    eprintln!("Downloading BART schedule data...");
    let client = reqwest::blocking::Client::builder()
        .timeout(StdDuration::from_secs(60))
        .build()
        .context("failed to build HTTP client")?;
    let bytes = client
        .get(url)
        .send()
        .with_context(|| format!("failed to fetch {url}"))?
        .error_for_status()
        .with_context(|| format!("GTFS schedule download returned an error for {url}"))?
        .bytes()
        .context("failed to read GTFS schedule response body")?;

    let tmp = path.with_extension("zip.tmp");
    fs::write(&tmp, &bytes).with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, &path)
        .with_context(|| format!("failed to move schedule into place at {}", path.display()))?;

    Ok(path)
}

fn read_entry<R: Read + std::io::Seek>(
    archive: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<String> {
    let mut entry = archive
        .by_name(name)
        .with_context(|| format!("GTFS archive is missing {name}"))?;
    let mut contents = String::new();
    entry
        .read_to_string(&mut contents)
        .with_context(|| format!("failed to read {name} from GTFS archive"))?;
    Ok(contents)
}

fn header_index(headers: &csv::StringRecord) -> HashMap<String, usize> {
    headers
        .iter()
        .enumerate()
        .map(|(idx, name)| (name.trim().to_string(), idx))
        .collect()
}

fn parse_calendar(data: &str) -> Result<Vec<Calendar>> {
    let mut reader = csv::Reader::from_reader(data.as_bytes());
    let index = header_index(reader.headers().context("calendar.txt has no header")?);
    let day_names = [
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
    ];

    let mut calendars = Vec::new();
    for record in reader.records() {
        let record = record.context("failed to read calendar.txt row")?;
        let get = |name: &str| {
            index
                .get(name)
                .and_then(|&idx| record.get(idx))
                .unwrap_or("")
        };

        let service_id = get("service_id").to_string();
        if service_id.is_empty() {
            continue;
        }

        let mut days = [false; 7];
        for (slot, day) in days.iter_mut().zip(day_names) {
            *slot = get(day) == "1";
        }

        let start = parse_gtfs_date(get("start_date"))?;
        let end = parse_gtfs_date(get("end_date"))?;

        calendars.push(Calendar {
            service_id,
            days,
            start,
            end,
        });
    }

    Ok(calendars)
}

#[allow(clippy::type_complexity)]
fn parse_calendar_dates(
    data: &str,
) -> Result<(
    HashMap<NaiveDate, HashSet<String>>,
    HashMap<NaiveDate, HashSet<String>>,
)> {
    let mut added: HashMap<NaiveDate, HashSet<String>> = HashMap::new();
    let mut removed: HashMap<NaiveDate, HashSet<String>> = HashMap::new();

    if data.trim().is_empty() {
        return Ok((added, removed));
    }

    let mut reader = csv::Reader::from_reader(data.as_bytes());
    let index = header_index(
        reader
            .headers()
            .context("calendar_dates.txt has no header")?,
    );

    for record in reader.records() {
        let record = record.context("failed to read calendar_dates.txt row")?;
        let get = |name: &str| {
            index
                .get(name)
                .and_then(|&idx| record.get(idx))
                .unwrap_or("")
        };

        let service_id = get("service_id").to_string();
        if service_id.is_empty() {
            continue;
        }
        let date = parse_gtfs_date(get("date"))?;
        match get("exception_type") {
            "1" => {
                added.entry(date).or_default().insert(service_id);
            }
            "2" => {
                removed.entry(date).or_default().insert(service_id);
            }
            _ => {}
        }
    }

    Ok((added, removed))
}

fn parse_trips(data: &str) -> Result<HashMap<String, TripInfo>> {
    let mut reader = csv::Reader::from_reader(data.as_bytes());
    let index = header_index(reader.headers().context("trips.txt has no header")?);

    let mut trips = HashMap::new();
    for record in reader.records() {
        let record = record.context("failed to read trips.txt row")?;
        let get = |name: &str| {
            index
                .get(name)
                .and_then(|&idx| record.get(idx))
                .unwrap_or("")
        };

        let trip_id = get("trip_id").to_string();
        if trip_id.is_empty() {
            continue;
        }

        trips.insert(
            trip_id,
            TripInfo {
                route_id: get("route_id").to_string(),
                service_id: get("service_id").to_string(),
                headsign: get("trip_headsign").to_string(),
            },
        );
    }

    Ok(trips)
}

fn parse_stop_times(data: &str) -> Result<HashMap<String, Vec<StopTime>>> {
    let mut reader = csv::Reader::from_reader(data.as_bytes());
    let index = header_index(reader.headers().context("stop_times.txt has no header")?);

    let mut stop_times: HashMap<String, Vec<StopTime>> = HashMap::new();
    for record in reader.records() {
        let record = record.context("failed to read stop_times.txt row")?;
        let get = |name: &str| {
            index
                .get(name)
                .and_then(|&idx| record.get(idx))
                .unwrap_or("")
        };

        let trip_id = get("trip_id").to_string();
        if trip_id.is_empty() {
            continue;
        }

        let departure = parse_gtfs_time(get("departure_time"));
        let arrival = parse_gtfs_time(get("arrival_time"));
        let (arrival, departure) = match (arrival, departure) {
            (Some(a), Some(d)) => (a, d),
            (Some(a), None) => (a, a),
            (None, Some(d)) => (d, d),
            (None, None) => continue,
        };

        let stop = StopTime {
            seq: get("stop_sequence").trim().parse().unwrap_or(0),
            arrival,
            departure,
            station: station_code_for_stop(get("stop_id")),
            pickup: get("pickup_type").trim().parse().unwrap_or(0),
            drop_off: get("drop_off_type").trim().parse().unwrap_or(0),
        };

        stop_times.entry(trip_id).or_default().push(stop);
    }

    for stops in stop_times.values_mut() {
        stops.sort_by_key(|stop| stop.seq);
    }

    Ok(stop_times)
}

fn resolve_target_date(args: &PlanArgs, today: NaiveDate) -> Result<NaiveDate> {
    if let Some(date) = &args.date {
        return NaiveDate::parse_from_str(date.trim(), "%Y-%m-%d")
            .with_context(|| format!("invalid --date '{date}', expected YYYY-MM-DD"));
    }

    if let Some(day) = &args.day {
        let weekday = parse_weekday(day)?;
        return Ok(next_weekday(today, weekday));
    }

    Ok(today)
}

fn next_weekday(today: NaiveDate, weekday: Weekday) -> NaiveDate {
    let mut date = today;
    while date.weekday() != weekday {
        date += Duration::days(1);
    }
    date
}

fn parse_weekday(input: &str) -> Result<Weekday> {
    match input.trim().to_ascii_lowercase().as_str() {
        "mon" | "monday" => Ok(Weekday::Mon),
        "tue" | "tues" | "tuesday" => Ok(Weekday::Tue),
        "wed" | "weds" | "wednesday" => Ok(Weekday::Wed),
        "thu" | "thur" | "thurs" | "thursday" => Ok(Weekday::Thu),
        "fri" | "friday" => Ok(Weekday::Fri),
        "sat" | "saturday" => Ok(Weekday::Sat),
        "sun" | "sunday" => Ok(Weekday::Sun),
        other => Err(anyhow!("unrecognised weekday '{other}'")),
    }
}

/// Parse a wall-clock arrival time like "14:00", "2:00pm", or "2 pm".
fn parse_clock(input: &str) -> Result<i64> {
    let trimmed = input.trim();
    let normalized = trimmed.to_ascii_lowercase().replace(' ', "");

    for fmt in ["%H:%M", "%I:%M%p", "%I%p"] {
        if let Ok(time) = NaiveTime::parse_from_str(&normalized, fmt) {
            return Ok(time.num_seconds_from_midnight() as i64);
        }
    }

    Err(anyhow!(
        "invalid time '{input}', expected HH:MM (24-hour) or e.g. 2:00pm"
    ))
}

fn parse_gtfs_date(value: &str) -> Result<NaiveDate> {
    NaiveDate::parse_from_str(value.trim(), "%Y%m%d")
        .with_context(|| format!("invalid GTFS date '{value}'"))
}

/// Parse a GTFS time (HH:MM:SS, where HH may exceed 24) into seconds past midnight.
fn parse_gtfs_time(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let mut parts = value.split(':');
    let hours: i64 = parts.next()?.trim().parse().ok()?;
    let minutes: i64 = parts.next()?.trim().parse().ok()?;
    let seconds: i64 = parts.next().unwrap_or("0").trim().parse().ok()?;
    Some(hours * 3600 + minutes * 60 + seconds)
}

/// Convert a service date plus seconds-past-midnight into an absolute Pacific
/// instant. Adding the duration to local midnight keeps after-midnight service
/// (>= 24:00:00) anchored to the correct real-world moment.
fn abs_dt(service_date: NaiveDate, secs: i64) -> DateTime<Tz> {
    let midnight = service_date
        .and_hms_opt(0, 0, 0)
        .expect("midnight is always valid");
    let local = PACIFIC
        .from_local_datetime(&midnight)
        .earliest()
        .or_else(|| PACIFIC.from_local_datetime(&midnight).latest())
        .unwrap_or_else(|| Utc.from_utc_datetime(&midnight).with_timezone(&PACIFIC));
    local + Duration::seconds(secs)
}

fn epoch_dt(epoch: i64) -> Option<DateTime<Tz>> {
    DateTime::from_timestamp(epoch, 0).map(|dt| dt.with_timezone(&PACIFIC))
}

fn format_dt(dt: DateTime<Tz>) -> String {
    dt.format("%-I:%M %p").to_string().to_lowercase()
}

fn format_duration(duration: Duration) -> String {
    let minutes = duration.num_minutes().max(0);
    format!("{minutes}m")
}

fn format_line(route_id: &str, headsign: &str) -> String {
    let route = format_route(route_id);
    match (route.is_empty(), headsign.is_empty()) {
        (false, false) => format!("{route} - {headsign}"),
        (false, true) => route,
        (true, false) => headsign.to_owned(),
        (true, true) => "?".to_owned(),
    }
}

fn render_table(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = headers.iter().map(|header| header.len()).collect();
    for row in rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(cell.len());
        }
    }

    let mut output = String::new();
    write_table_row(&mut output, &widths, headers.iter().copied());
    let separator: Vec<String> = widths.iter().map(|width| "-".repeat(*width)).collect();
    write_table_row(&mut output, &widths, separator.iter().map(String::as_str));
    for row in rows {
        write_table_row(&mut output, &widths, row.iter().map(String::as_str));
    }
    output
}

fn write_table_row<'a>(
    output: &mut String,
    widths: &[usize],
    cells: impl Iterator<Item = &'a str>,
) {
    use std::fmt::Write as _;
    for (index, cell) in cells.enumerate() {
        if index > 0 {
            output.push_str("  ");
        }
        let _ = write!(output, "{cell:<width$}", width = widths[index]);
    }
    output.push('\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cal(service_id: &str, days: [bool; 7], start: &str, end: &str) -> Calendar {
        Calendar {
            service_id: service_id.to_string(),
            days,
            start: parse_gtfs_date(start).unwrap(),
            end: parse_gtfs_date(end).unwrap(),
        }
    }

    fn stop(seq: i64, station: &str, secs: i64) -> StopTime {
        StopTime {
            seq,
            arrival: secs,
            departure: secs,
            station: station.to_string(),
            pickup: 0,
            drop_off: 0,
        }
    }

    #[test]
    fn parses_gtfs_times_including_after_midnight() {
        assert_eq!(parse_gtfs_time("14:00:00"), Some(50_400));
        assert_eq!(parse_gtfs_time("25:30:00"), Some(91_800));
        assert_eq!(parse_gtfs_time("00:00:00"), Some(0));
        assert_eq!(parse_gtfs_time(""), None);
    }

    #[test]
    fn parses_clock_times() {
        assert_eq!(parse_clock("14:00").unwrap(), 50_400);
        assert_eq!(parse_clock("2:00pm").unwrap(), 50_400);
        assert_eq!(parse_clock("2:00 PM").unwrap(), 50_400);
        assert_eq!(parse_clock("9:05").unwrap(), 32_700);
        assert!(parse_clock("nope").is_err());
    }

    #[test]
    fn after_midnight_service_maps_to_next_day() {
        let service_date = NaiveDate::from_ymd_opt(2026, 6, 3).unwrap();
        let dt = abs_dt(service_date, parse_gtfs_time("25:30:00").unwrap());
        // 25:30 on the 3rd is 01:30 on the 4th, Pacific.
        assert_eq!(
            dt.date_naive(),
            NaiveDate::from_ymd_opt(2026, 6, 4).unwrap()
        );
        assert_eq!(dt.hour(), 1);
        assert_eq!(dt.minute(), 30);
    }

    #[test]
    fn active_services_honour_weekday_range_and_exceptions() {
        let wednesday = NaiveDate::from_ymd_opt(2026, 6, 3).unwrap();
        let weekday = [true, true, true, true, true, false, false];
        let weekend = [false, false, false, false, false, true, true];

        let mut removed = HashMap::new();
        removed
            .entry(wednesday)
            .or_insert_with(HashSet::new)
            .insert("WK".to_string());
        let mut added = HashMap::new();
        added
            .entry(wednesday)
            .or_insert_with(HashSet::new)
            .insert("SPECIAL".to_string());

        let schedule = Schedule {
            calendars: vec![
                cal("WK", weekday, "20260101", "20261231"),
                cal("WE", weekend, "20260101", "20261231"),
                cal("OLD", weekday, "20200101", "20201231"),
            ],
            added,
            removed,
            trips: HashMap::new(),
            stop_times: HashMap::new(),
        };

        let active = schedule.active_services(wednesday);
        assert!(active.contains("SPECIAL"), "added exception applies");
        assert!(!active.contains("WK"), "removed exception wins");
        assert!(!active.contains("WE"), "weekend service inactive midweek");
        assert!(!active.contains("OLD"), "out-of-range service excluded");
    }

    #[test]
    fn direct_segment_requires_correct_direction() {
        // EMBR (seq 1) -> POWL (seq 2): valid south/west-bound.
        let southbound = vec![stop(1, "EMBR", 100), stop(2, "POWL", 220)];
        assert_eq!(
            direct_segment(&southbound, "EMBR", "POWL"),
            Some((100, 220))
        );

        // Reverse trip: POWL before EMBR, so EMBR->POWL must NOT match.
        let northbound = vec![stop(1, "POWL", 100), stop(2, "EMBR", 220)];
        assert_eq!(direct_segment(&northbound, "EMBR", "POWL"), None);

        // Trip that never reaches POWL.
        let short = vec![stop(1, "EMBR", 100), stop(2, "MONT", 160)];
        assert_eq!(direct_segment(&short, "EMBR", "POWL"), None);
    }

    #[test]
    fn direct_segment_skips_non_boardable_origin() {
        let mut stops = vec![stop(1, "EMBR", 100), stop(2, "POWL", 220)];
        stops[0].pickup = 1; // cannot board at EMBR
        assert_eq!(direct_segment(&stops, "EMBR", "POWL"), None);
    }
}
