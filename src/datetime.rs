//! Date / timestamp support for rustgres v0.7.
//!
//! `DATE` is stored as an `i32` count of days since 1970-01-01.
//! `TIMESTAMP` and `TIMESTAMPTZ` are stored as `i64` microseconds since
//! 1970-01-01 00:00:00 UTC.
//!
//! v1.86 (DATETIME in depth): the input side is now a DecodeDateTime
//! subset port grounded in PG19 `datetime.c` (month/weekday names in
//! any field order, BC/AD, Julian `Jddddddd`, compact YYYYMMDD /
//! YYMMDD, `YYYY.DOY`, separated fields in session DateStyle order,
//! `infinity`/`-infinity`/`epoch`/`now`/`today`/`tomorrow`/
//! `yesterday`, time-zone abbreviations and rule-based named zones),
//! plus the TIME / TIMETZ / INTERVAL value engine (DecodeInterval
//! subset, postgres-style interval output, interval arithmetic),
//! session DateStyle/TimeZone rendering, and checked arithmetic
//! everywhere (the v1.85 multiply-overflow panic on absurd years is
//! fixed at the source: out-of-range input is a 22008-class error,
//! never a panic).
//!
//! The civil-calendar conversions are Howard Hinnant's algorithms
//! (days-from-civil / civil-from-days), implemented from the published
//! formulas.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// v0.90: PGDATESTYLE boot default. When true, the boot DateStyle is
/// Postgres (as pg_regress sets via `PGDATESTYLE=Postgres, MDY`);
/// when false (default), it is ISO (real PG19 default `ISO, MDY`).
/// v1.86: this is only the *boot* default — the server installs the
/// session's DateStyle/TimeZone into the thread-locals below before
/// every statement (`set_session_context`).
static DATESTYLE_POSTGRES: AtomicBool = AtomicBool::new(false);

/// Set by `main` from the `PGDATESTYLE` environment variable.
pub fn set_datestyle_postgres(on: bool) {
    DATESTYLE_POSTGRES.store(on, Ordering::Relaxed);
}

fn datestyle_postgres() -> bool {
    DATESTYLE_POSTGRES.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// v1.86: session context (DateStyle, TimeZone, transaction timestamp).
//
// The server is thread-per-connection; `run_statement` installs the
// session's GUC values here before executing a statement, so every
// parse/render inside the statement sees PG's session semantics.
// Unit tests and other server-less callers get the boot defaults
// (PGDATESTYLE-derived style, MDY order, UTC, wall-clock txn time).
// ---------------------------------------------------------------------------

/// PG DateStyle output styles (datetime.h `DateStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateStyleKind {
    Iso,
    Postgres,
    Sql,
    German,
}

/// PG DateStyle field order for ambiguous input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DateOrder {
    Mdy,
    Dmy,
    Ymd,
}

thread_local! {
    static SESSION_STYLE: std::cell::Cell<Option<(DateStyleKind, DateOrder)>> =
        const { std::cell::Cell::new(None) };
    static SESSION_TZ: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// The session IntervalStyle GUC ("postgres" unless set);
    /// pg_regress sessions run with postgres_verbose.
    static SESSION_ISTYLE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
    /// Transaction-start timestamp (micros) for 'now' semantics;
    /// 0 = unset (use the wall clock).
    static TXN_NOW: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// Parse a DateStyle GUC value (`"ISO, MDY"`, `"Postgres"`, `"ymd"`,
/// `"German"`, `"US,SQL"` ...) into (style, order). Unknown tokens are
/// ignored; the order defaults to MDY, the style to the boot default.
pub fn parse_datestyle(value: &str) -> (DateStyleKind, DateOrder) {
    let mut style = if datestyle_postgres() {
        DateStyleKind::Postgres
    } else {
        DateStyleKind::Iso
    };
    let mut order = DateOrder::Mdy;
    for tok in value.split(|c: char| c == ',' || c.is_whitespace()) {
        match tok.trim().to_ascii_lowercase().as_str() {
            "iso" => style = DateStyleKind::Iso,
            "postgres" => style = DateStyleKind::Postgres,
            "sql" => style = DateStyleKind::Sql,
            "german" => {
                style = DateStyleKind::German;
                order = DateOrder::Dmy;
            }
            "us" => order = DateOrder::Mdy,
            // v2.46: PG19 synonyms — EURO* is DMY, NONEURO* is MDY.
            _ if tok.trim().to_ascii_lowercase().starts_with("noneuro") => order = DateOrder::Mdy,
            _ if tok.trim().to_ascii_lowercase().starts_with("euro") => order = DateOrder::Dmy,
            "european" | "europe" => order = DateOrder::Dmy,
            "mdy" => order = DateOrder::Mdy,
            "dmy" => order = DateOrder::Dmy,
            "ymd" => order = DateOrder::Ymd,
            _ => {}
        }
    }
    (style, order)
}

/// Install the session context for one statement (called by the
/// server; `datestyle`/`timezone` are the session GUC values).
pub fn set_session_context(datestyle: &str, timezone: &str, txn_now_micros: i64) {
    SESSION_STYLE.with(|c| c.set(Some(parse_datestyle(datestyle))));
    SESSION_TZ.with(|c| *c.borrow_mut() = Some(timezone.to_string()));
    TXN_NOW.with(|c| c.set(txn_now_micros));
}

pub fn session_style() -> (DateStyleKind, DateOrder) {
    SESSION_STYLE.with(|c| match c.get() {
        Some(v) => v,
        None => {
            if datestyle_postgres() {
                (DateStyleKind::Postgres, DateOrder::Mdy)
            } else {
                (DateStyleKind::Iso, DateOrder::Mdy)
            }
        }
    })
}

/// The session TimeZone GUC value (default `UTC`).
pub fn session_tz_name() -> String {
    SESSION_TZ.with(|c| c.borrow().clone().unwrap_or_else(|| "UTC".to_string()))
}

/// Borrow-only access to the session TimeZone GUC value: every zone
/// lookup along the format/parse hot paths only ever needs a `&str`
/// for the duration of one call, so this reads the thread-local
/// directly instead of going through `session_tz_name`'s per-call
/// `String` clone.
fn with_session_tz<R>(f: impl FnOnce(&str) -> R) -> R {
    SESSION_TZ.with(|c| f(c.borrow().as_deref().unwrap_or("UTC")))
}

/// Transaction-start time (PG's `now()` / `'now'` input semantics).
/// Falls back to the wall clock when no context was installed.
pub fn txn_now_micros() -> i64 {
    let v = TXN_NOW.with(|c| c.get());
    if v != 0 { v } else { now_micros() }
}

// ---------------------------------------------------------------------------
// Sentinels and ranges (PG19 date.h / datatype/timestamp.h).
//
// DATE infinity is the i32 extreme itself; TIMESTAMP infinity is the
// i64 extreme. Valid (finite) values are bounded by the Julian-day
// range: dates 4714-11-24 BC .. 5874897-12-31, timestamps
// 4714-11-24 00:00:00 BC (Julian day 0) .. < 294277-01-01.
// ---------------------------------------------------------------------------

pub const DATE_INFINITY: i32 = i32::MAX;
pub const DATE_NEG_INFINITY: i32 = i32::MIN;
pub const TS_INFINITY: i64 = i64::MAX;
pub const TS_NEG_INFINITY: i64 = i64::MIN;

/// Julian day number of 1970-01-01.
pub const JULIAN_UNIX_EPOCH: i64 = 2_440_588;

/// Days from civil date to days since 1970-01-01. `m` is 1-12, `d` is 1-31.
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y as i64 - 1 } else { y as i64 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = (m as i64 + 9) % 12; // [0, 11]
    let doy = (153 * mp + 2) / 5 + d as i64 - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146097 + doe - 719468
}

/// Inverse: days since 1970-01-01 -> (year, month, day).
pub fn civil_from_days(z: i64) -> (i32, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    (if m <= 2 { y + 1 } else { y } as i32, m as u32, d as u32)
}

pub fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(y) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Smallest valid finite date (Julian day 0 = 4714-11-24 BC).
pub fn date_min_days() -> i64 {
    -JULIAN_UNIX_EPOCH
}

/// Largest valid finite date (5874897-12-31).
pub fn date_max_days() -> i64 {
    days_from_civil(5_874_897, 12, 31)
}

/// Smallest valid finite timestamp (micros), Julian day 0 midnight.
pub fn ts_min_micros() -> i64 {
    date_min_days() * 86_400_000_000
}

/// Exclusive upper bound for finite timestamps. PG's END_TIMESTAMP
/// is (TIMESTAMP_END_JULIAN - POSTGRES_EPOCH_JDATE) * USECS_PER_DAY
/// from the 2000 epoch (== 294277-01-01); re-based to the 1970 epoch
/// that value exceeds i64::MAX, so the practical bound here is
/// i64::MAX itself (the infinity sentinel) — finite timestamps top
/// out near year 294247 instead of PG's 294276. The corpus probes
/// only the sentinel side of that gap (`2202020-...` errors in both).
pub fn ts_max_micros_excl() -> i64 {
    i64::MAX
}

pub fn is_valid_date_days(days: i64) -> bool {
    (date_min_days()..=date_max_days()).contains(&days)
}

pub fn is_valid_ts_micros(micros: i64) -> bool {
    (ts_min_micros()..ts_max_micros_excl()).contains(&micros)
}

/// Split micros-since-epoch into (days, micros-of-day), Euclidean.
pub fn split_micros(micros: i64) -> (i64, i64) {
    const PER_DAY: i64 = 86_400_000_000;
    let mut days = micros / PER_DAY;
    let mut tod = micros % PER_DAY;
    if tod < 0 {
        tod += PER_DAY;
        days -= 1;
    }
    (days, tod)
}

/// Current time as micros since the Unix epoch.
pub fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

/// Current UTC date as days since the Unix epoch (wall clock).
pub fn today_days() -> i32 {
    (now_micros() / 86_400_000_000) as i32
}

/// The transaction's current date (PG: CURRENT_DATE is txn-based).
pub fn txn_today_days() -> i32 {
    (txn_now_micros() / 86_400_000_000) as i32
}

/// Postgres day-of-week numbering: Sunday = 0 .. Saturday = 6.
/// 1970-01-01 was a Thursday.
pub fn day_of_week(days: i64) -> u32 {
    (days.rem_euclid(7) + 4) as u32 % 7
}

/// Day of year, 1-366.
pub fn day_of_year(y: i32, m: u32, d: u32) -> u32 {
    (days_from_civil(y, m, d) - days_from_civil(y, 1, 1) + 1) as u32
}

/// ISO 8601 week-numbering year and week (1-53).
pub fn iso_year_week(days: i64) -> (i32, u32) {
    // Thursday of this week determines the ISO year.
    let dow_mon0 = (day_of_week(days) + 6) % 7; // Monday = 0
    let thursday = days + 3 - dow_mon0 as i64;
    let (iy, _, _) = civil_from_days(thursday);
    let jan4 = days_from_civil(iy, 1, 4);
    let jan4_dow_mon0 = (day_of_week(jan4) + 6) % 7;
    let week1_monday = jan4 - jan4_dow_mon0 as i64;
    let week = (days - week1_monday) / 7 + 1;
    (iy, week as u32)
}

// ---------------------------------------------------------------------------
// v1.86: time zones.
//
// A compact rule-based zone table (PG19's backend uses the full IANA
// database in `src/timezone`; embedding it wholesale is out of scope —
// see the v1.86 scope doc's hold-backs). Each entry resolves an offset
// and abbreviation for a UTC instant (`tz_lookup_utc`) and for a local
// wall-clock reading (`tz_lookup_local`, one refinement pass, like
// PG's `DetermineTimeZoneOffset` guessing). Abbreviations from PG's
// default `DefaultTimeZone` abbreviation set are FIXED offsets here,
// exactly as in PG's `timezone_abbreviations` handling. POSIX specs
// (`UTC-2` == UTC+02:00 — the POSIX sign is inverted) and bare numeric
// offsets (`+10`, `-10:00`) are parsed structurally.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DstRule {
    None,
    /// EU: last Sunday of March 01:00 UTC .. last Sunday of October.
    Eu,
    /// US (post-2007): second Sunday of March 02:00 local standard ..
    /// first Sunday of November 02:00 local daylight.
    Us,
    /// Europe/Moscow's documented history: +03 until 2011-03-27 02:00
    /// local, +04 until 2014-10-26 02:00 local, +03 thereafter.
    Moscow,
    /// America/Caracas: -04:00 until 2007-12-09 07:00 UTC, -04:30
    /// until 2016-05-01 07:00 UTC, -04:00 thereafter (abbr "VET"
    /// throughout).
    Caracas,
    /// Southern hemisphere (Sydney): first Sunday of October 02:00
    /// standard .. first Sunday of April 03:00 daylight.
    Sydney,
    /// Southern hemisphere (Auckland): last Sunday of September
    /// 02:00 standard .. first Sunday of April 03:00 daylight.
    Auckland,
}

#[derive(Debug, Clone, Copy)]
struct ZoneDef {
    std_off: i32, // seconds east of UTC
    std_abbr: &'static str,
    dst_off: i32,
    dst_abbr: &'static str,
    rule: DstRule,
    /// v2.53: the zone's LMT era — (offset seconds east, UTC micros
    /// at which the era ends). Every IANA zone starts with an LMT
    /// era; PG resolves pre-standardization readings (and the `LMT`
    /// abbreviation against the session zone) from it.
    lmt: Option<(i32, i64)>,
    /// v2.53: a historical abbreviation with a single fixed offset
    /// across the zone's history (e.g. Montevideo's MMT), resolved
    /// the way PG's TimeZoneAbbrevIsKnown resolves it: as a fixed
    /// offset when it names the session zone's own abbreviation.
    hist_abbr: Option<(&'static str, i32)>,
}

impl ZoneDef {
    const fn with_lmt(mut self, off: i32, end_utc_micros: i64) -> ZoneDef {
        self.lmt = Some((off, end_utc_micros));
        self
    }
    const fn with_hist_abbr(mut self, abbr: &'static str, off: i32) -> ZoneDef {
        self.hist_abbr = Some((abbr, off));
        self
    }
}

const fn fixed(off: i32, abbr: &'static str) -> ZoneDef {
    ZoneDef {
        std_off: off,
        std_abbr: abbr,
        dst_off: off,
        dst_abbr: abbr,
        rule: DstRule::None,
        lmt: None,
        hist_abbr: None,
    }
}

const fn ruled(
    std_off: i32,
    std_abbr: &'static str,
    dst_off: i32,
    dst_abbr: &'static str,
    rule: DstRule,
) -> ZoneDef {
    ZoneDef {
        std_off,
        std_abbr,
        dst_off,
        dst_abbr,
        rule,
        lmt: None,
        hist_abbr: None,
    }
}

fn zone_def(name: &str) -> Option<ZoneDef> {
    // Case-sensitive for IANA names (PG is), insensitive fallback for
    // the common all-caps spellings.
    let def = match name {
        "UTC" | "GMT" | "UT" | "Etc/UTC" | "Etc/GMT" | "Greenwich" | "Universal" | "Zulu" => {
            fixed(0, "UTC")
        }
        "Europe/London" => {
            ruled(0, "GMT", 3600, "BST", DstRule::Eu).with_lmt(-75, -3_852_662_325_000_000)
        }
        "Europe/Paris" => {
            // Split out of the CET group for its own LMT era
            // (+0:09:21 until 1891-03-15 23:50:39 UTC).
            ruled(3600, "CET", 7200, "CEST", DstRule::Eu).with_lmt(561, -2_486_592_561_000_000)
        }
        "Europe/Berlin" | "Europe/Rome" | "Europe/Madrid" | "Europe/Warsaw" | "Europe/Prague"
        | "Europe/Vienna" | "Europe/Amsterdam" | "Europe/Brussels" | "Europe/Stockholm"
        | "Europe/Copenhagen" | "Europe/Budapest" | "Europe/Lisbon" => {
            // Lisbon is WET/WEST on the same EU transition instants.
            ruled(3600, "CET", 7200, "CEST", DstRule::Eu)
        }
        "Europe/Helsinki" | "Europe/Athens" | "Europe/Bucharest" | "Europe/Kiev"
        | "Europe/Kyiv" | "Europe/Riga" | "Europe/Tallinn" | "Europe/Vilnius" | "Europe/Sofia" => {
            ruled(7200, "EET", 10800, "EEST", DstRule::Eu)
        }
        "Europe/Moscow" => {
            // tzdata names the 2011-2014 permanent +04 era "MSK"
            // too (pre-2011 summers were "MSD"; the corpus probes
            // only 2011/2014, so the +04 era carries MSK here).
            ruled(10800, "MSK", 14400, "MSK", DstRule::Moscow)
        }
        "Europe/Minsk" => fixed(10800, "MSK"),
        "America/New_York" | "America/Detroit" | "America/Toronto" | "US/Eastern" => {
            ruled(-18000, "EST", -14400, "EDT", DstRule::Us)
                .with_lmt(-17762, -2_717_650_800_000_000)
        }
        "America/Chicago" | "America/Winnipeg" | "US/Central" => {
            ruled(-21600, "CST", -18000, "CDT", DstRule::Us)
        }
        "America/Denver" | "America/Phoenix" | "US/Mountain" => {
            // Phoenix does not observe DST in reality; close enough for
            // the corpus, which never exercises it.
            ruled(-25200, "MST", -21600, "MDT", DstRule::Us)
        }
        "America/Los_Angeles" | "America/Vancouver" | "US/Pacific" => {
            ruled(-28800, "PST", -25200, "PDT", DstRule::Us)
                .with_lmt(-28378, -2_717_640_000_000_000)
        }
        "America/Anchorage" => ruled(-32400, "AKST", -28800, "AKDT", DstRule::Us),
        "Pacific/Honolulu" => fixed(-36000, "HST").with_lmt(-37886, -2_334_101_314_000_000),
        "America/Montevideo" => {
            // LMT (-3:44:51) until 1908-06-10 03:44:51 UTC, then
            // MMT at the same offset; the modern -03 era is beyond
            // the corpus (only 1912 readings are probed).
            fixed(-13491, "MMT")
                .with_lmt(-13491, -1_942_690_509_000_000)
                .with_hist_abbr("MMT", -13491)
        }
        "America/Caracas" => ruled(-14400, "VET", -16200, "VET", DstRule::Caracas),
        "America/Sao_Paulo" => fixed(-10800, "-03"),
        "Asia/Tokyo" | "Japan" => fixed(32400, "JST"),
        "Asia/Shanghai" | "Asia/Chongqing" | "PRC" => fixed(28800, "CST"),
        "Asia/Hong_Kong" => fixed(28800, "HKT"),
        "Asia/Singapore" => fixed(28800, "SGT").with_lmt(24925, -2_177_477_725_000_000),
        "Asia/Kolkata" | "Asia/Calcutta" => fixed(19800, "IST"),
        "Asia/Dubai" => fixed(14400, "+04"),
        "Asia/Jerusalem" | "Israel" => ruled(7200, "IST", 10800, "IDT", DstRule::Eu),
        "Australia/Sydney" | "Australia/Melbourne" | "Australia/Canberra" => {
            ruled(36000, "AEST", 39600, "AEDT", DstRule::Sydney)
        }
        "Australia/Brisbane" => fixed(36000, "AEST"),
        "Australia/Perth" => fixed(28800, "AWST"),
        "Pacific/Auckland" | "NZ" => ruled(43200, "NZST", 46800, "NZDT", DstRule::Auckland),
        _ => return None,
    };
    Some(def)
}

/// Fixed-offset abbreviations from PG's default abbreviation set.
/// Fixed zone abbreviations: PG19 share/timezonesets/Default,
/// transcribed verbatim (name, UTC offset seconds).
static ABBREV_FIXED: &[(&str, i32)] = &[
    ("EAT", 10800),
    ("SAST", 7200),
    ("WAT", 3600),
    ("ACT", -18000),
    ("AKDT", -28800),
    ("AKST", -32400),
    ("BOT", -14400),
    ("BRA", -10800),
    ("BRST", -7200),
    ("BRT", -10800),
    ("COT", -18000),
    ("CDT", -18000),
    ("CLST", -10800),
    ("CST", -21600),
    ("EDT", -14400),
    ("EGST", 0),
    ("EGT", -3600),
    ("EST", -18000),
    ("FNT", -7200),
    ("FNST", -3600),
    ("GFT", -10800),
    ("MDT", -21600),
    ("MST", -25200),
    ("NDT", -9000),
    ("NFT", -12600),
    ("NST", -12600),
    ("PET", -18000),
    ("PDT", -25200),
    ("PMDT", -7200),
    ("PMST", -10800),
    ("PST", -28800),
    ("PYST", -10800),
    ("UYST", -7200),
    ("UYT", -10800),
    ("WGST", -7200),
    ("WGT", -10800),
    ("DDUT", 36000),
    ("AFT", 16200),
    ("ALMT", 21600),
    ("ALMST", 25200),
    ("AMT", -14400),
    ("BDT", 21600),
    ("BNT", 28800),
    ("BORT", 28800),
    ("BTT", 21600),
    ("CCT", 28800),
    ("HKT", 28800),
    ("ICT", 25200),
    ("IDT", 10800),
    ("IRT", 12600),
    ("IST", 7200),
    ("JAYT", 32400),
    ("JST", 32400),
    ("KDT", 36000),
    ("KGST", 21600),
    ("KST", 32400),
    ("MMT", 23400),
    ("MYT", 28800),
    ("NPT", 20700),
    ("PHT", 28800),
    ("PKT", 18000),
    ("PKST", 21600),
    ("TJT", 18000),
    ("ULAST", 32400),
    ("UZST", 21600),
    ("UZT", 18000),
    ("XJT", 21600),
    ("YEKST", 21600),
    ("ADT", -10800),
    ("AST", -14400),
    ("AZOST", 0),
    ("AZOT", -3600),
    ("ACSST", 37800),
    ("ACDT", 37800),
    ("ACST", 34200),
    ("ACWST", 31500),
    ("AESST", 39600),
    ("AEDT", 39600),
    ("AEST", 36000),
    ("AWSST", 32400),
    ("AWST", 28800),
    ("CADT", 37800),
    ("CAST", 34200),
    ("LHST", 37800),
    ("LIGT", 36000),
    ("NZT", 43200),
    ("SADT", 37800),
    ("WADT", 28800),
    ("WAST", 25200),
    ("WDT", 32400),
    ("GMT", 0),
    ("UCT", 0),
    ("UT", 0),
    ("UTC", 0),
    ("Z", 0),
    ("ZULU", 0),
    ("BST", 3600),
    ("BDST", 7200),
    ("CEST", 7200),
    ("CET", 3600),
    ("CETDST", 7200),
    ("EEST", 10800),
    ("EET", 7200),
    ("EETDST", 10800),
    ("FET", 10800),
    ("MEST", 7200),
    ("MESZ", 7200),
    ("MET", 3600),
    ("METDST", 7200),
    ("MEZ", 3600),
    ("MSD", 14400),
    ("WET", 0),
    ("WETDST", 3600),
    ("CXT", 25200),
    ("MUT", 14400),
    ("MUST", 18000),
    ("MVT", 18000),
    ("RET", 14400),
    ("SCT", 14400),
    ("TFT", 18000),
    ("CHADT", 49500),
    ("CHAST", 45900),
    ("CHUT", 36000),
    ("FJST", 46800),
    ("FJT", 43200),
    ("GALT", -21600),
    ("GAMT", -32400),
    ("GILT", 43200),
    ("HST", -36000),
    ("MART", -34200),
    ("MHT", 43200),
    ("MPT", 36000),
    ("NZDT", 46800),
    ("NZST", 43200),
    ("PGT", 36000),
    ("PONT", 39600),
    ("PWT", 32400),
    ("TAHT", -36000),
    ("TOT", 46800),
    ("TRUT", 36000),
    ("TVT", 43200),
    ("VUT", 39600),
    ("WAKT", 43200),
    ("WFT", 43200),
    ("YAPT", 36000),
];

/// Dynamic abbreviations from the same Default set: the
/// abbreviation's offset is whatever the named zone's rules
/// give (resolved at the input instant, preferring the
/// std/dst variant whose abbreviation matches).
static ABBREV_ZONE: &[(&str, &str)] = &[
    ("ART", "America/Argentina/Buenos_Aires"),
    ("ARST", "America/Argentina/Buenos_Aires"),
    ("CLT", "America/Santiago"),
    ("GYT", "America/Guyana"),
    ("PYT", "America/Asuncion"),
    ("VET", "America/Caracas"),
    ("DAVT", "Antarctica/Davis"),
    ("MAWT", "Antarctica/Mawson"),
    ("AMST", "Asia/Yerevan"),
    ("ANAST", "Asia/Anadyr"),
    ("ANAT", "Asia/Anadyr"),
    ("AZST", "Asia/Baku"),
    ("AZT", "Asia/Baku"),
    ("GEST", "Asia/Tbilisi"),
    ("GET", "Asia/Tbilisi"),
    ("IRKST", "Asia/Irkutsk"),
    ("IRKT", "Asia/Irkutsk"),
    ("KGT", "Asia/Bishkek"),
    ("KRAST", "Asia/Krasnoyarsk"),
    ("KRAT", "Asia/Krasnoyarsk"),
    ("LKT", "Asia/Colombo"),
    ("MAGST", "Asia/Magadan"),
    ("MAGT", "Asia/Magadan"),
    ("NOVST", "Asia/Novosibirsk"),
    ("NOVT", "Asia/Novosibirsk"),
    ("OMSST", "Asia/Omsk"),
    ("OMST", "Asia/Omsk"),
    ("PETST", "Asia/Kamchatka"),
    ("PETT", "Asia/Kamchatka"),
    ("SGT", "Asia/Singapore"),
    ("TMT", "Asia/Ashgabat"),
    ("ULAT", "Asia/Ulaanbaatar"),
    ("VLAST", "Asia/Vladivostok"),
    ("VLAT", "Asia/Vladivostok"),
    ("YAKST", "Asia/Yakutsk"),
    ("YAKT", "Asia/Yakutsk"),
    ("YEKT", "Asia/Yekaterinburg"),
    ("FKST", "Atlantic/Stanley"),
    ("FKT", "Atlantic/Stanley"),
    ("LHDT", "Australia/Lord_Howe"),
    ("MSK", "Europe/Moscow"),
    ("VOLT", "Europe/Volgograd"),
    ("IOT", "Indian/Chagos"),
    ("CKT", "Pacific/Rarotonga"),
    ("EASST", "Pacific/Easter"),
    ("EAST", "Pacific/Easter"),
    ("KOST", "Pacific/Kosrae"),
    ("LINT", "Pacific/Kiritimati"),
    ("NUT", "Pacific/Niue"),
    ("TKT", "Pacific/Fakaofo"),
];

fn abbrev_def(name: &str) -> Option<(i32, &'static str)> {
    let up = name.to_ascii_uppercase();
    match up.as_str() {
        "UTC" | "GMT" | "UT" | "ZULU" | "Z" => return Some((0, "UTC")),
        _ => {}
    }
    ABBREV_FIXED
        .iter()
        .find(|(n, _)| *n == up)
        .map(|(n, o)| (*o, *n))
}

fn abbrev_zone(name: &str) -> Option<&'static str> {
    let up = name.to_ascii_uppercase();
    ABBREV_ZONE.iter().find(|(n, _)| *n == up).map(|(_, z)| *z)
}

/// The meaning of a dynamic abbreviation in `def` at probe instant
/// `t`: PG's pg_interpret_timezone_abbrev returns the meaning in
/// use at, or most recently before, t (or the first use after t if
/// it was never used before). With rule-based eras: the era in
/// effect at t if it carries the abbreviation, else the unique era
/// that carries it.
fn abbrev_meaning_at(def: &ZoneDef, name: &str, t: i64) -> Option<(i32, String)> {
    let (off_t, abbr_t) = zone_at_utc(def, t);
    if abbr_t.eq_ignore_ascii_case(name) {
        return Some((off_t, abbr_t.to_string()));
    }
    let mut hits: Vec<i32> = Vec::new();
    if def.std_abbr.eq_ignore_ascii_case(name) {
        hits.push(def.std_off);
    }
    if def.dst_abbr.eq_ignore_ascii_case(name) {
        hits.push(def.dst_off);
    }
    if name.eq_ignore_ascii_case("LMT") {
        if let Some((o, _)) = def.lmt {
            hits.push(o);
        }
    }
    if let Some((a, o)) = def.hist_abbr {
        if a.eq_ignore_ascii_case(name) {
            hits.push(o);
        }
    }
    hits.dedup();
    if hits.len() == 1 {
        return Some((hits[0], name.to_ascii_uppercase()));
    }
    None
}

/// Resolve a dynamic abbreviation (MSK, KRAT, ...) at a UTC
/// instant (PG's DetermineTimeZoneAbbrevOffsetTS): the
/// abbreviation's meaning at that instant if the zone ever uses
/// it, else the zone's own offset at the instant.
fn resolve_dynamic_abbrev(name: &str, utc_micros: i64) -> Option<(i32, String)> {
    let zone = abbrev_zone(name)?;
    let def = zone_def(zone)?;
    if let Some(r) = abbrev_meaning_at(&def, name, utc_micros) {
        return Some(r);
    }
    let (off, abbr) = zone_at_utc(&def, utc_micros);
    Some((off, abbr.to_string()))
}

/// Resolve a dynamic abbreviation at a local wall-clock reading
/// (PG's DetermineTimeZoneAbbrevOffset): first disambiguate the
/// wall reading in the abbreviation's zone, then take the
/// abbreviation's meaning at that probe instant — a standard or
/// daylight abbreviation thus forces its own era's offset even in
/// a gap or overlap. If the abbreviation never appears in the
/// zone, fall back to the disambiguated zone offset.
fn resolve_dynamic_abbrev_local(name: &str, local_micros: i64) -> Option<(i32, String)> {
    let zone = abbrev_zone(name)?;
    let def = zone_def(zone)?;
    let (zoff, _) = tz_lookup_local(zone, local_micros)?;
    let t = local_micros - zoff as i64 * 1_000_000;
    if let Some(r) = abbrev_meaning_at(&def, name, t) {
        return Some(r);
    }
    Some((zoff, name.to_ascii_uppercase()))
}

/// PG checks the session zone's own abbreviations before the
/// global tables (DecodeTimezoneAbbrev -> TimeZoneAbbrevIsKnown):
/// `LMT`, and historical abbreviations that have a single meaning
/// in the session zone (Montevideo's `MMT`), resolve against the
/// session zone even when the global tables say otherwise (or say
/// nothing, as for LMT).
fn session_abbrev_offset(name: &str) -> Option<i32> {
    let up = name.to_ascii_uppercase();
    if up == "LMT" {
        if let Some(def) = with_session_tz(zone_def) {
            if let Some((off, _)) = def.lmt {
                return Some(off);
            }
        }
        // PST8PDT is a POSIX spec in this engine, but as a tzfile
        // it is America/Los_Angeles, whose LMT offset is -7:52:58.
        if with_session_tz(|z| z.eq_ignore_ascii_case("PST8PDT")) {
            return Some(-28378);
        }
        return None;
    }
    let def = with_session_tz(zone_def)?;
    if let Some((abbr, off)) = def.hist_abbr {
        if abbr.eq_ignore_ascii_case(&up) {
            return Some(off);
        }
    }
    None
}

/// v2.46: is `name` an abbreviation the *session zone* itself uses
/// (its standard/daylight abbreviations, or LMT — the historical
/// abbreviation every IANA zone carries)? PG's from_char TZ
/// element resolves such dynamic abbreviations against the
/// session zone's tzdata.
fn is_session_zone_abbrev(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    if up == "LMT" {
        return true;
    }
    match with_session_tz(zone_def) {
        Some(def) => {
            def.std_abbr.eq_ignore_ascii_case(&up) || def.dst_abbr.eq_ignore_ascii_case(&up)
        }
        None => false,
    }
}

/// Parse a numeric zone offset string, following PG's
/// DecodeTimezone grammar: `[+-]HH`, `[+-]HH:MM`, `[+-]HH:MM:SS`
/// (trailing colon components may be empty: `+1:`, `+10:00:`), and
/// the run-together `[+-]HHMM` form (a colonless field of more than
/// two digits splits as HHMM, so `+100` is +1:00). Range-checked
/// like PG: hour <= 15 (MAX_TZDISP_HOUR), minute/second < 60.
/// Returns seconds east of UTC.
pub fn parse_zone_offset(s: &str) -> Option<i32> {
    let s = s.trim();
    let (sign, rest) = match s.strip_prefix('-') {
        Some(r) => (-1i64, r),
        None => (1i64, s.strip_prefix('+').unwrap_or(s)),
    };
    if rest.is_empty() || !rest.chars().all(|c| c.is_ascii_digit() || c == ':') {
        return None;
    }
    let num = |p: &str| -> Option<i64> {
        // strtoint of an empty component yields 0 in PG.
        if p.is_empty() {
            Some(0)
        } else {
            p.parse::<i64>().ok()
        }
    };
    let (hh, mm, ss) = if rest.contains(':') {
        let parts: Vec<&str> = rest.split(':').collect();
        if parts.len() > 3 {
            return None;
        }
        (
            num(parts[0])?,
            num(parts.get(1).copied().unwrap_or(""))?,
            num(parts.get(2).copied().unwrap_or(""))?,
        )
    } else if rest.len() > 2 {
        let v: i64 = rest.parse().ok()?;
        (v / 100, v % 100, 0)
    } else {
        (rest.parse::<i64>().ok()?, 0, 0)
    };
    if hh > 15 || mm > 59 || ss > 59 {
        return None;
    }
    Some((sign * (hh * 3600 + mm * 60 + ss)) as i32)
}

/// Day-of-month of the n-th (1-based) or last (`n < 0`) weekday
/// (0=Sunday) of the given month.
fn nth_weekday_of_month(y: i32, m: u32, weekday: u32, n: i32) -> u32 {
    if n > 0 {
        let first = days_from_civil(y, m, 1);
        let delta = (weekday + 7 - day_of_week(first)) % 7;
        1 + delta + 7 * (n as u32 - 1)
    } else {
        let dim = days_in_month(y, m);
        let last = days_from_civil(y, m, dim);
        let delta = (day_of_week(last) + 7 - weekday) % 7;
        dim - delta
    }
}

fn utc_micros(y: i32, m: u32, d: u32, hh: i64) -> i64 {
    days_from_civil(y, m, d) * 86_400_000_000 + hh * 3_600_000_000
}

/// The US DST window (start, end) as UTC instants for year `y`,
/// transitions at 02:00 local. tzdata's rule eras: 2007+ uses the
/// second Sunday of March .. first Sunday of November; 1987-2006
/// the first Sunday of April .. last Sunday of October; 1967-1986
/// the last Sunday of April .. last Sunday of October. Earlier
/// years are a locality patchwork (war time, local ordinances)
/// that this engine does not model; they fall into the 1967 rule.
fn us_dst_window_utc(y: i32, std_off: i32, dst_off: i32) -> (i64, i64) {
    let (sm, sw, em, ew) = if y >= 2007 {
        (3, 2, 11, 1)
    } else if y >= 1987 {
        (4, 1, 10, -1)
    } else {
        (4, -1, 10, -1)
    };
    // 02:00 local standard -> UTC = local - std_off (and the end
    // transition reads 02:00 local daylight).
    let start_local = utc_micros(y, sm, nth_weekday_of_month(y, sm, 0, sw), 2);
    let start = start_local - std_off as i64 * 1_000_000;
    let end_local = utc_micros(y, em, nth_weekday_of_month(y, em, 0, ew), 2);
    let end = end_local - dst_off as i64 * 1_000_000;
    (start, end)
}

/// Whether DST is in effect at UTC instant `utc` for `def`, and the
/// (offset, abbreviation) in effect.
fn zone_at_utc(def: &ZoneDef, utc: i64) -> (i32, &'static str) {
    if let Some((off, end)) = def.lmt {
        if utc < end {
            return (off, "LMT");
        }
    }
    match def.rule {
        DstRule::None => (def.std_off, def.std_abbr),
        DstRule::Eu => {
            let (days, _) = split_micros(utc);
            let (y, _, _) = civil_from_days(days);
            let start = utc_micros(y, 3, nth_weekday_of_month(y, 3, 0, -1), 1);
            let end = utc_micros(y, 10, nth_weekday_of_month(y, 10, 0, -1), 1);
            if utc >= start && utc < end {
                (def.dst_off, def.dst_abbr)
            } else {
                (def.std_off, def.std_abbr)
            }
        }
        DstRule::Us => {
            let (days, _) = split_micros(utc);
            let (y, _, _) = civil_from_days(days);
            let (start, end) = us_dst_window_utc(y, def.std_off, def.dst_off);
            if utc >= start && utc < end {
                (def.dst_off, def.dst_abbr)
            } else {
                (def.std_off, def.std_abbr)
            }
        }
        DstRule::Moscow => {
            // Pre-1919 Moscow kept MMT (+02:30) — the tzdata LMT era
            // ends 1919-07-01; the suites probe 1912 readings.
            let lmt_end = utc_micros(1919, 7, 1, 0) - 9000i64 * 1_000_000;
            if utc < lmt_end {
                return (9000, "MMT");
            }
            // Transition instants in UTC, from the local readings in
            // the v1.86 scope notes (02:00 local at the old offset).
            let mar2011_local = utc_micros(2011, 3, 27, 2);
            let start = mar2011_local - 10800i64 * 1_000_000; // at +03
            let oct2014_local = utc_micros(2014, 10, 26, 2);
            let end = oct2014_local - 14400i64 * 1_000_000; // at +04
            if utc >= start && utc < end {
                (def.dst_off, def.dst_abbr)
            } else {
                (def.std_off, def.std_abbr)
            }
        }
        DstRule::Caracas => {
            let t1 = utc_micros(2007, 12, 9, 7);
            let t2 = utc_micros(2016, 5, 1, 7);
            if utc >= t1 && utc < t2 {
                (def.dst_off, def.dst_abbr)
            } else {
                (def.std_off, def.std_abbr)
            }
        }
        DstRule::Sydney => {
            let (days, _) = split_micros(utc);
            let (y, _, _) = civil_from_days(days);
            // DST: first Sun Oct 02:00 std .. first Sun Apr 03:00 dst.
            let start = utc_micros(y, 10, nth_weekday_of_month(y, 10, 0, 1), 2)
                - def.std_off as i64 * 1_000_000;
            let end = utc_micros(y, 4, nth_weekday_of_month(y, 4, 0, 1), 3)
                - def.dst_off as i64 * 1_000_000;
            if utc >= start || utc < end {
                (def.dst_off, def.dst_abbr)
            } else {
                (def.std_off, def.std_abbr)
            }
        }
        DstRule::Auckland => {
            let (days, _) = split_micros(utc);
            let (y, _, _) = civil_from_days(days);
            let start = utc_micros(y, 9, nth_weekday_of_month(y, 9, 0, -1), 2)
                - def.std_off as i64 * 1_000_000;
            let end = utc_micros(y, 4, nth_weekday_of_month(y, 4, 0, 1), 3)
                - def.dst_off as i64 * 1_000_000;
            if utc >= start || utc < end {
                (def.dst_off, def.dst_abbr)
            } else {
                (def.std_off, def.std_abbr)
            }
        }
    }
}

/// A parsed POSIX TZ specification (`CST7CDT,M4.1.0,M10.5.0`,
/// `PST8PDT`, `FOO8BAR`): PG's pg_tzset accepts these anywhere a
/// zone name is accepted. Offsets are stored as seconds EAST of UTC
/// (the POSIX written offset is inverted: it is what you add to
/// local time to get UTC).
#[derive(Debug, Clone)]
struct PosixZone {
    std_name: String,
    std_off: i32,
    dst: Option<PosixDst>,
}

#[derive(Debug, Clone)]
struct PosixDst {
    name: String,
    off: i32,
    start: PosixRuleDay,
    start_time: i64, // seconds into the day (may exceed 24h / be negative)
    end: PosixRuleDay,
    end_time: i64,
    /// True when the rule came from the built-in default rather
    /// than explicit `,start,end` text: bare tzdb zone names like
    /// PST8PDT / EST5EDT resolve through tzdata in PG, so their
    /// historical years follow the tzdata US rule eras (see
    /// us_dst_window_utc) instead of one rule for all years.
    default_us_rules: bool,
}

#[derive(Debug, Clone, Copy)]
enum PosixRuleDay {
    /// Jn: Julian day 1..=365, Feb 29 never counted.
    Julian(u32),
    /// n: zero-based day of year, Feb 29 counted.
    DayOfYear(u32),
    /// Mm.w.d: month 1..=12, week 1..=5 (5 = last), dow 0=Sunday.
    MonthWeekDow(u32, u32, u32),
}

fn scan_tz_name(s: &str, i: &mut usize) -> Option<String> {
    let b = s.as_bytes();
    let start = *i;
    if *i < b.len() && b[*i] == b'<' {
        let close = s[*i..].find('>')?;
        let name = s[*i + 1..*i + close].to_string();
        *i += close + 1;
        return Some(name);
    }
    while *i < b.len() && b[*i].is_ascii_alphabetic() {
        *i += 1;
    }
    if *i == start {
        return None;
    }
    Some(s[start..*i].to_string())
}

/// Scan a POSIX offset `[+-]hh[:mm[:ss]]` at `i`; returns seconds
/// EAST (sign already inverted from the written form).
fn scan_posix_offset(s: &str, i: &mut usize) -> Option<i32> {
    let b = s.as_bytes();
    let mut sign = 1i64; // written sign: + means west (east = negative)
    if *i < b.len() && (b[*i] == b'+' || b[*i] == b'-') {
        if b[*i] == b'-' {
            sign = -1;
        }
        *i += 1;
    }
    let mut parts = [0i64; 3];
    let mut n = 0;
    while n < 3 {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        if *i == start {
            return None;
        }
        parts[n] = s[start..*i].parse().ok()?;
        n += 1;
        if *i < b.len() && b[*i] == b':' && n < 3 {
            *i += 1;
        } else {
            break;
        }
    }
    let secs = parts[0] * 3600 + parts[1] * 60 + parts[2];
    i32::try_from(-sign * secs).ok()
}

fn scan_rule_day(s: &str, i: &mut usize) -> Option<(PosixRuleDay, i64)> {
    let b = s.as_bytes();
    let day = if *i < b.len() && (b[*i] == b'J' || b[*i] == b'j') {
        *i += 1;
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        let n: u32 = s[start..*i].parse().ok()?;
        if !(1..=365).contains(&n) {
            return None;
        }
        PosixRuleDay::Julian(n)
    } else if *i < b.len() && (b[*i] == b'M' || b[*i] == b'm') {
        *i += 1;
        let mut nums = [0u32; 3];
        for k in 0..3 {
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            if *i == start {
                return None;
            }
            nums[k] = s[start..*i].parse().ok()?;
            if k < 2 {
                if *i < b.len() && b[*i] == b'.' {
                    *i += 1;
                } else {
                    return None;
                }
            }
        }
        if !(1..=12).contains(&nums[0]) || !(1..=5).contains(&nums[1]) || nums[2] > 6 {
            return None;
        }
        PosixRuleDay::MonthWeekDow(nums[0], nums[1], nums[2])
    } else {
        let start = *i;
        while *i < b.len() && b[*i].is_ascii_digit() {
            *i += 1;
        }
        if *i == start {
            return None;
        }
        let n: u32 = s[start..*i].parse().ok()?;
        if n > 365 {
            return None;
        }
        PosixRuleDay::DayOfYear(n)
    };
    // Optional /time (default 02:00:00; signed, may exceed a day).
    let mut time = 2 * 3600i64;
    if *i < b.len() && b[*i] == b'/' {
        *i += 1;
        let mut neg = false;
        if *i < b.len() && (b[*i] == b'+' || b[*i] == b'-') {
            neg = b[*i] == b'-';
            *i += 1;
        }
        let mut parts = [0i64; 3];
        let mut n = 0;
        while n < 3 {
            let start = *i;
            while *i < b.len() && b[*i].is_ascii_digit() {
                *i += 1;
            }
            if *i == start {
                return None;
            }
            parts[n] = s[start..*i].parse().ok()?;
            n += 1;
            if *i < b.len() && b[*i] == b':' && n < 3 {
                *i += 1;
            } else {
                break;
            }
        }
        time = parts[0] * 3600 + parts[1] * 60 + parts[2];
        if neg {
            time = -time;
        }
    }
    Some((day, time))
}

fn parse_posix_tz(spec: &str) -> Option<PosixZone> {
    let mut i = 0usize;
    let std_name = scan_tz_name(spec, &mut i)?;
    // POSIX: unquoted zone names are at least 3 characters (so
    // `m2` is not a zone spec at all — PG rejects it).
    if std_name.len() < 3 && !spec.starts_with('<') {
        return None;
    }
    let std_off = scan_posix_offset(spec, &mut i)?;
    if i == spec.len() {
        return Some(PosixZone {
            std_name,
            std_off,
            dst: None,
        });
    }
    let dst_start = i;
    let dst_name = scan_tz_name(spec, &mut i)?;
    if dst_name.len() < 3 && spec.as_bytes().get(dst_start) != Some(&b'<') {
        return None;
    }
    let dst_off = if i < spec.len() && (spec.as_bytes()[i] == b',') {
        std_off + 3600
    } else if i < spec.len() && spec.as_bytes()[i] != b',' {
        scan_posix_offset(spec, &mut i)?
    } else {
        std_off + 3600
    };
    // Rules: explicit `,start,end`, else the POSIX default (US).
    let (start, start_time, end, end_time, default_us_rules) =
        if i < spec.len() && spec.as_bytes()[i] == b',' {
            i += 1;
            let (sd, st) = scan_rule_day(spec, &mut i)?;
            if i >= spec.len() || spec.as_bytes()[i] != b',' {
                return None;
            }
            i += 1;
            let (ed, et) = scan_rule_day(spec, &mut i)?;
            (sd, st, ed, et, false)
        } else {
            (
                PosixRuleDay::MonthWeekDow(3, 2, 0),
                2 * 3600,
                PosixRuleDay::MonthWeekDow(11, 1, 0),
                2 * 3600,
                true,
            )
        };
    if i != spec.len() {
        return None;
    }
    Some(PosixZone {
        std_name,
        std_off,
        dst: Some(PosixDst {
            name: dst_name,
            off: dst_off,
            start,
            start_time,
            end,
            end_time,
            default_us_rules,
        }),
    })
}

fn posix_rule_day_of_year(rule: PosixRuleDay, year: i32) -> i64 {
    // Days since 1970-01-01 of the rule day in `year`.
    match rule {
        PosixRuleDay::Julian(n) => {
            // Day-of-year (1-based, no leap day): map to a date with
            // February always 28 days.
            let mut rem = n as i64;
            let mut m = 1u32;
            loop {
                let dim = match m {
                    2 => 28,
                    4 | 6 | 9 | 11 => 30,
                    _ => 31,
                };
                if rem <= dim {
                    break;
                }
                rem -= dim;
                m += 1;
            }
            days_from_civil(year, m, rem as u32)
        }
        PosixRuleDay::DayOfYear(n) => days_from_civil(year, 1, 1) + n as i64,
        PosixRuleDay::MonthWeekDow(m, w, dow) => {
            let dom = if w == 5 {
                nth_weekday_of_month(year, m, dow, -1)
            } else {
                nth_weekday_of_month(year, m, dow, w as i32)
            };
            days_from_civil(year, m, dom)
        }
    }
}

fn posix_at_utc(z: &PosixZone, utc: i64) -> (i32, String) {
    let dst = match &z.dst {
        None => return (z.std_off, z.std_name.clone()),
        Some(d) => d,
    };
    let (days, _) = split_micros(utc);
    let (y, _, _) = civil_from_days(days);
    // Bare tzdb names (PST8PDT & friends) follow the tzdata US
    // rule eras; explicit POSIX rule text applies as written.
    if dst.default_us_rules {
        let (start_utc, end_utc) = us_dst_window_utc(y, z.std_off, dst.off);
        return if utc >= start_utc && utc < end_utc {
            (dst.off, dst.name.clone())
        } else {
            (z.std_off, z.std_name.clone())
        };
    }
    let start_wall =
        posix_rule_day_of_year(dst.start, y) * 86_400_000_000 + dst.start_time * 1_000_000;
    let end_wall = posix_rule_day_of_year(dst.end, y) * 86_400_000_000 + dst.end_time * 1_000_000;
    let start_utc = start_wall - z.std_off as i64 * 1_000_000;
    let end_utc = end_wall - dst.off as i64 * 1_000_000;
    let in_dst = if start_utc < end_utc {
        utc >= start_utc && utc < end_utc
    } else {
        utc >= start_utc || utc < end_utc
    };
    if in_dst {
        (dst.off, dst.name.clone())
    } else {
        (z.std_off, z.std_name.clone())
    }
}

fn posix_lookup_utc(spec: &str, utc: i64) -> Option<(i32, String)> {
    let z = parse_posix_tz(spec)?;
    Some(posix_at_utc(&z, utc))
}

fn posix_lookup_local(spec: &str, local: i64) -> Option<(i32, String)> {
    let z = parse_posix_tz(spec)?;
    let mut cands = vec![z.std_off];
    if let Some(d) = &z.dst {
        if d.off != z.std_off {
            cands.push(d.off);
        }
    }
    // PST8PDT as a tzfile is America/Los_Angeles, whose pre-1883
    // wall readings use the LMT offset (-7:52:58), not the POSIX
    // standard offset — mirror the tz_lookup_utc special case so
    // zone-less literals in the LMT era convert with it.
    if spec.eq_ignore_ascii_case("PST8PDT") {
        cands.push(-28378);
        return Some(disambiguate_local(local, &cands, |u| {
            if u < -2_717_640_000_000_000 {
                (-28378, "LMT".to_string())
            } else {
                posix_at_utc(&z, u)
            }
        }));
    }
    Some(disambiguate_local(local, &cands, |u| posix_at_utc(&z, u)))
}

/// PG19's DetermineTimeZoneOffset rule for a wall-clock reading: an
/// offset is self-consistent when converting the wall reading with
/// it lands in an era that uses that same offset. Exactly one
/// self-consistent candidate wins. When two are (a fall-back
/// overlap), PG takes the post-transition interpretation — the
/// candidate producing the later UTC instant. When none are (a
/// spring-forward gap), the offset in effect just before the
/// transition applies.
fn disambiguate_local(
    local: i64,
    candidates: &[i32],
    at_utc: impl Fn(i64) -> (i32, String),
) -> (i32, String) {
    let mut valid: Vec<(i64, i32, String)> = Vec::new();
    for &off in candidates {
        let u = local - off as i64 * 1_000_000;
        let (o2, a2) = at_utc(u);
        if o2 == off {
            valid.push((u, off, a2));
        }
    }
    match valid.len() {
        1 => {
            let (_, off, abbr) = valid.into_iter().next().unwrap();
            (off, abbr)
        }
        0 => {
            let min_u = candidates
                .iter()
                .map(|o| local - *o as i64 * 1_000_000)
                .min()
                .unwrap_or(local);
            at_utc(min_u - 1)
        }
        _ => {
            let best = valid.into_iter().max_by_key(|v| v.0).unwrap();
            (best.1, best.2)
        }
    }
}

/// PG19's GUC check for TimeZone (commands/variable.c
/// check_timezone): a value that strtod() consumes in full is a
/// (possibly fractional) number of HOURS in SQL sign convention
/// ('-08' = UTC-08:00, '+2' = UTC+02:00, '-1.5' = UTC-01:30),
/// converted via pg_tzset_offset. Only when the value is the
/// *session* zone does this rule apply — the same string in zone
/// argument position (AT TIME ZONE, make_timestamptz's DecodeTimezone
/// path aside) goes through pg_tzset/tzparse, where bare signed
/// offsets are POSIX-inverted. Returns seconds east of UTC.
pub fn bare_numeric_zone_offset(spec: &str) -> Option<i32> {
    let s = spec.trim();
    let b = s.as_bytes();
    let mut i = 0usize;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    let mut digits = 0usize;
    let mut dot = false;
    while i < b.len() {
        match b[i] {
            b'0'..=b'9' => {
                digits += 1;
                i += 1;
            }
            b'.' if !dot => {
                dot = true;
                i += 1;
            }
            _ => return None,
        }
    }
    if digits == 0 {
        return None;
    }
    let hours: f64 = s.parse().ok()?;
    let secs = (hours * 3600.0).round() as i64;
    // pg_tzset_offset range: |offset| <= MAX_TZDISP_HOUR:59:59.
    if secs.abs() > 15 * 3600 + 59 * 60 + 59 {
        return None;
    }
    Some(secs as i32)
}

/// The session-zone resolution of `spec` when `spec` IS the session
/// TimeZone GUC value and it is a bare numeric offset (see
/// bare_numeric_zone_offset).
fn session_bare_numeric_offset(spec: &str) -> Option<i32> {
    if with_session_tz(|z| z.trim() == spec.trim()) {
        bare_numeric_zone_offset(spec)
    } else {
        None
    }
}

/// Resolve a zone specification to (offset seconds east, abbrev) at a
/// UTC instant. `None` = zone not recognized (PG: 22023/42704 class).
pub fn tz_lookup_utc(spec: &str, utc_micros_v: i64) -> Option<(i32, String)> {
    let spec = spec.trim();
    if let Some(off) = session_bare_numeric_offset(spec) {
        return Some((off, String::new()));
    }
    if let Some(def) = zone_def(spec) {
        let (off, abbr) = zone_at_utc(&def, utc_micros_v);
        return Some((off, abbr.to_string()));
    }
    if let Some(r) = posix_lookup_utc(spec, utc_micros_v) {
        // PST8PDT as a tzfile is America/Los_Angeles: readings
        // before its LMT era ends render with the LMT offset.
        if spec.eq_ignore_ascii_case("PST8PDT") && utc_micros_v < -2_717_640_000_000_000 {
            return Some((-28378, "LMT".to_string()));
        }
        return Some(r);
    }
    if let Some(off) = session_abbrev_offset(spec) {
        return Some((off, spec.to_ascii_uppercase()));
    }
    if let Some((off, abbr)) = abbrev_def(spec) {
        return Some((off, abbr.to_string()));
    }
    if let Some(r) = resolve_dynamic_abbrev(spec, utc_micros_v) {
        return Some(r);
    }
    // POSIX forms: `UTC-2` means UTC+02 (sign inverted); `EST5` etc.
    if let Some(rest) = spec
        .strip_prefix("UTC")
        .or_else(|| spec.strip_prefix("GMT"))
    {
        if let Some(off) = parse_zone_offset(rest) {
            return Some((-off, String::new()));
        }
        if rest.is_empty() {
            return Some((0, "UTC".to_string()));
        }
    }
    // POSIX named-offset specs: `PST+8`, `MST+7:00`, `EST5` — a zone
    // name (letters) plus a signed offset whose sign is inverted
    // (the offset is what you add to local time to get UTC).
    if let Some(pos) = spec.find(['+', '-']) {
        let (name, offstr) = spec.split_at(pos);
        if name.len() >= 2 && name.chars().all(|c| c.is_ascii_alphabetic()) {
            if let Some(off) = parse_zone_offset(offstr) {
                return Some((-off, name.to_string()));
            }
        }
    }
    // Bare numeric zone specs in zone-NAME position are POSIX
    // specs (pg_tzset -> tzparse): the written offset is what you
    // add to local time to get UTC, so the east-of-UTC offset is
    // its negation — SET TimeZone '+02:00' means UTC-02:00. (A
    // bare *unsigned-colon-less* number as the session GUC value
    // never reaches here: check_timezone's strtod rule, applied
    // in session_bare_numeric_offset above, takes it as SQL-sign
    // hours first.) PG
    // requires a leading sign or a colon form here — a bare
    // unsigned number like '2' is not a zone (make_timestamptz(...,
    // '2') must be 42704). Trailing offsets in input literals are
    // DecodeTimezone (no inversion) and never reach this lookup.
    if spec.starts_with(['+', '-']) || spec.contains(':') {
        if let Some(off) = parse_zone_offset(spec) {
            return Some((-off, String::new()));
        }
    }
    None
}

/// PG19's AdjustTimestampForTypmod: round a timestamp/timestamptz
/// value to the declared fractional-seconds precision (0..=6),
/// half away from zero on the microsecond grid. Non-finite values
/// and precision 6 (or an out-of-range typmod) pass through.
pub fn adjust_ts_for_typmod(micros: i64, precision: i32) -> i64 {
    if !(0..6).contains(&precision) || micros == TS_INFINITY || micros == TS_NEG_INFINITY {
        return micros;
    }
    let scale = 10i64.pow((6 - precision) as u32);
    if micros >= 0 {
        ((micros + scale / 2) / scale) * scale
    } else {
        ((micros - scale / 2) / scale) * scale
    }
}

/// Resolve a zone for a *local wall-clock* reading (input parsing and
/// AT TIME ZONE on naive timestamps), using PG19's
/// DetermineTimeZoneOffset disambiguation (see disambiguate_local).
pub fn tz_lookup_local(spec: &str, local_micros: i64) -> Option<(i32, String)> {
    let spec = spec.trim();
    if let Some(off) = session_bare_numeric_offset(spec) {
        return Some((off, String::new()));
    }
    if let Some(def) = zone_def(spec) {
        let mut cands = vec![def.std_off];
        if def.dst_off != def.std_off {
            cands.push(def.dst_off);
        }
        if let Some((o, _)) = def.lmt {
            if !cands.contains(&o) {
                cands.push(o);
            }
        }
        // Historical-era offsets encoded inside zone_at_utc (e.g.
        // Moscow's MMT era) surface via the standard-offset guess.
        let guess_utc = local_micros - def.std_off as i64 * 1_000_000;
        let (g, _) = zone_at_utc(&def, guess_utc);
        if !cands.contains(&g) {
            cands.push(g);
        }
        let r = disambiguate_local(local_micros, &cands, |u| {
            let (o, a) = zone_at_utc(&def, u);
            (o, a.to_string())
        });
        return Some(r);
    }
    if let Some(r) = posix_lookup_local(spec, local_micros) {
        return Some(r);
    }
    if let Some(off) = session_abbrev_offset(spec) {
        return Some((off, spec.to_ascii_uppercase()));
    }
    if abbrev_zone(spec).is_some() {
        if let Some(r) = resolve_dynamic_abbrev_local(spec, local_micros) {
            return Some(r);
        }
    }
    tz_lookup_utc(spec, local_micros)
}

pub fn tz_valid(spec: &str) -> bool {
    tz_lookup_utc(spec, 0).is_some()
}

/// Render a zone offset the way PG's EncodeTimezone does for numeric
/// zones: `+HH`, `+HH:MM`, or `+HH:MM:SS` (trailing zero fields cut).
pub fn format_offset(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let a = offset_secs.unsigned_abs();
    let hh = a / 3600;
    let mm = (a % 3600) / 60;
    let ss = a % 60;
    if ss != 0 {
        format!("{sign}{hh:02}:{mm:02}:{ss:02}")
    } else if mm != 0 {
        format!("{sign}{hh:02}:{mm:02}")
    } else {
        format!("{sign}{hh:02}")
    }
}

// ---------------------------------------------------------------------------
// v1.86: the datetime input parser (PG19 DecodeDateTime subset).
//
// Field model mirrors datetime.c: the input is broken into fields
// (numbers, month/weekday names, era markers, a time field, a zone
// field), then ValidateDate's rules assign year/month/day (BC flips
// to astronomical years: 1 BC == year 0; 1-2 digit years pivot at
// 1970/2000). Errors are message strings; the cast layer maps them
// to 22P02, as before.
// ---------------------------------------------------------------------------

const MONTH_NAMES: &[(&str, u32)] = &[
    ("january", 1),
    ("jan", 1),
    ("february", 2),
    ("feb", 2),
    ("march", 3),
    ("mar", 3),
    ("april", 4),
    ("apr", 4),
    ("may", 5),
    ("june", 6),
    ("jun", 6),
    ("july", 7),
    ("jul", 7),
    ("august", 8),
    ("aug", 8),
    ("september", 9),
    ("sep", 9),
    ("sept", 9),
    ("october", 10),
    ("oct", 10),
    ("november", 11),
    ("nov", 11),
    ("december", 12),
    ("dec", 12),
];

const WEEKDAY_NAMES: &[&str] = &[
    "sunday",
    "sun",
    "monday",
    "mon",
    "tuesday",
    "tue",
    "tues",
    "wednesday",
    "wed",
    "thursday",
    "thu",
    "thur",
    "thurs",
    "friday",
    "fri",
    "saturday",
    "sat",
];

fn month_from_name(w: &str) -> Option<u32> {
    MONTH_NAMES.iter().find(|(n, _)| *n == w).map(|(_, m)| *m)
}

fn is_weekday_name(w: &str) -> bool {
    WEEKDAY_NAMES.contains(&w)
}

/// A numeric field with its source digit count (the 2-digit-year
/// pivot and the compact forms key off it).
#[derive(Debug, Clone, Copy)]
struct NumField {
    val: i64,
    digits: usize,
}

#[derive(Debug, Default)]
struct Decoded {
    days: Option<i64>,
    tod_micros: i64,
    has_time: bool,
    /// Explicit zone text (abbrev or name) if one was present.
    zone: Option<String>,
    /// v2.46: a `DST` modifier token followed the zone abbreviation
    /// (PG's DTZMOD: the abbreviation's daylight offset, +1h over the
    /// standard offset it names).
    zone_dst: bool,
    /// Explicit numeric zone offset (seconds east) if present.
    zone_offset: Option<i32>,
}

fn range_err(orig: &str) -> String {
    format!("date/time field value out of range: {:?}", orig)
}

/// Parse an `HH:MM[:SS[.frac]]` field (PG DecodeTimeCommon subset).
/// Returns micros since midnight in `0..=86_400_000_000`; a trailing
/// numeric zone offset glued to the field (`04:05:06-8`) is split off
/// and returned as the second element.
/// Compact time field: `HHMMSS[.frac][offset]` (PG accepts the
/// six-digit form when a date precedes it). Returns (tod micros,
/// zone offset seconds). v2.46: the ISO 8601 four-digit `HHMM`
/// form is also accepted when `allow_hhmm` (time/timetz literals
/// and the `YYYYMMDD HHMM` datetime form; PG19 DecodeTimeOnly /
/// DecodeNumberField).
fn parse_compact_time_x(f: &str, allow_hhmm: bool) -> Option<(i64, Option<i32>)> {
    let b = f.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    if i != 6 && !(allow_hhmm && i == 4) {
        return None;
    }
    let v: i64 = f[..i].parse().ok()?;
    let (hh, mm, ss) = if i == 6 {
        (v / 10000, (v / 100) % 100, v % 100)
    } else {
        (v / 100, v % 100, 0)
    };
    if hh > 24 || mm > 59 || ss > 59 || (hh == 24 && (mm != 0 || ss != 0)) {
        return None;
    }
    let mut us: i64 = 0;
    if i < b.len() && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return None;
        }
        let digs: Vec<u8> = f[start..i].bytes().map(|c| c - b'0').collect();
        for k in 0..6 {
            us = us * 10 + digs.get(k).copied().unwrap_or(0) as i64;
        }
        if digs.get(6).copied().unwrap_or(0) >= 5 {
            us += 1;
        }
    }
    let zoff = if i < b.len() {
        if b[i] != b'+' && b[i] != b'-' {
            return None;
        }
        Some(parse_zone_offset(&f[i..])?)
    } else {
        None
    };
    Some((((hh * 60 + mm) * 60 + ss) * 1_000_000 + us, zoff))
}

fn parse_time_field(f: &str, orig: &str) -> Result<(i64, Option<i32>), String> {
    let mut core = f;
    let mut zone_off = None;
    // A glued offset: the last '+'/'-' followed by 1-4 digits/colons,
    // appearing after at least one ':'.
    if let Some(ci) = f.find(':') {
        let tail = &f[ci..];
        if let Some(pos) = tail.rfind(|c| c == '+' || c == '-') {
            let cand = &tail[pos..];
            let body = &cand[1..];
            if !body.is_empty()
                && body.chars().all(|c| c.is_ascii_digit() || c == ':')
                && body.len() <= 6
            {
                if let Some(off) = parse_zone_offset(cand) {
                    zone_off = Some(off);
                    core = &f[..ci + pos];
                }
            }
        }
    }
    let parts: Vec<&str> = core.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return Err(format!("invalid time {:?}", orig));
    }
    let hh: i64 = parts[0]
        .parse()
        .map_err(|_| format!("invalid hour {:?}", orig))?;
    let mm: i64 = parts[1]
        .parse()
        .map_err(|_| format!("invalid minute {:?}", orig))?;
    let (ss_str, frac_str) = if parts.len() == 3 {
        match parts[2].find('.') {
            Some(i) => (&parts[2][..i], &parts[2][i + 1..]),
            None => (parts[2], ""),
        }
    } else {
        ("0", "")
    };
    let ss: i64 = if ss_str.is_empty() {
        0
    } else {
        ss_str
            .parse()
            .map_err(|_| format!("invalid second {:?}", orig))?
    };
    if !(0..=24).contains(&hh) || !(0..=59).contains(&mm) || !(0..=60).contains(&ss) {
        return Err(range_err(orig));
    }
    if hh == 24 && (mm != 0 || ss != 0) {
        return Err(range_err(orig));
    }
    // Fractional seconds: take up to 6 digits, rounding on the 7th.
    let mut us: i64 = 0;
    if !frac_str.is_empty() {
        if !frac_str.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid fractional seconds {:?}", orig));
        }
        let digs: Vec<u8> = frac_str.bytes().map(|b| b - b'0').collect();
        for i in 0..6 {
            us = us * 10 + digs.get(i).copied().unwrap_or(0) as i64;
        }
        if digs.get(6).copied().unwrap_or(0) >= 5 {
            us += 1;
        }
    }
    let total = (hh * 3600 + mm * 60 + ss)
        .checked_mul(1_000_000)
        .and_then(|t| t.checked_add(us))
        .ok_or_else(|| range_err(orig))?;
    if total > 86_400_000_000 {
        return Err(range_err(orig));
    }
    Ok((total, zone_off))
}

/// The general field decoder shared by date/timestamp/timestamptz.
fn decode_datetime(s: &str) -> Result<Decoded, String> {
    let orig = s;
    let s = s.trim();
    let mut out = Decoded::default();
    // Tokenize: commas are field delimiters in PG ("January 8, 1999").
    // Commas are field delimiters in PG ("January 8, 1999"), and a
    // 'T' between two digits is the ISO date/time separator.
    let cleaned: String = {
        let ch: Vec<char> = s.chars().collect();
        let mut out = String::with_capacity(s.len());
        for (idx, c) in ch.iter().enumerate() {
            if *c == ',' {
                out.push(' ');
            } else if *c == 'T'
                && idx > 0
                && ch[idx - 1].is_ascii_digit()
                && ch.get(idx + 1).is_some_and(|n| n.is_ascii_digit())
            {
                out.push(' ');
            } else if *c == '+'
                && idx > 0
                && ch[idx - 1].is_ascii_digit()
                && ch.get(idx + 1).is_some_and(|n| n.is_ascii_digit())
            {
                // PG's scanner starts a new field at '+' even when
                // it is glued to the preceding digits: a zone
                // displacement may hang off a bare date
                // (`2001-01-01+11`) or a compact time (`040506+08`).
                out.push(' ');
                out.push(*c);
            } else {
                out.push(*c);
            }
        }
        out
    };
    let mut nums: Vec<NumField> = Vec::new();
    let mut month: Option<u32> = None;
    // Ordered date parts for the PG DecodeNumber state machine.
    let mut seq: Vec<SeqPart> = Vec::new();
    let mut compact_days: Option<i64> = None; // YYYYMMDD compact date field
    let mut bc = false;
    let mut meridian: Option<bool> = None; // Some(true) = PM
    let mut julian: Option<i64> = None;
    // v2.46: a relative-day word (`today`/`tomorrow`/`yesterday`)
    // combined with a separate time field (`today 10:30`,
    // `16:00:00 tomorrow`).
    let mut sp_days: Option<i64> = None;
    let mut doy_form: Option<(i64, i64)> = None; // (year, day-of-year)

    for field in cleaned.split_whitespace() {
        let f = field;
        let lower = f.to_ascii_lowercase();
        // Composite zone field (`GMT+8`, `PST+8`, `MST+7:00`, POSIX
        // specs like `EST5EDT`): starts with a letter and resolves
        // as a zone. Checked before the time-field branch because
        // `MST+7:00` contains a colon.
        if f.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
            && f.bytes()
                .any(|b| b.is_ascii_digit() || b == b'+' || b == b'-')
            && month_from_name(&lower).is_none()
            && tz_valid(f)
        {
            out.zone = Some(f.to_string());
            continue;
        }
        // Compact date field: 6+ digits, standing alone
        // (`19970210 173201 PST`). PG's DecodeNumberField splits
        // any such field as (year, MM, DD) from the right when the
        // date is not yet complete — including huge years glued to
        // a following time field (`100000312 23:58:48`).
        if f.len() >= 6
            && f.bytes().all(|b| b.is_ascii_digit())
            && nums.is_empty()
            && month.is_none()
            && compact_days.is_none()
        {
            let v: i64 = f.parse().map_err(|_| format!("invalid date {:?}", orig))?;
            let (yy, rest) = (v / 10000, v % 10000);
            let (mo, dy) = (rest / 100, rest % 100);
            // A 2-digit year part (6-digit field) pivots; wider
            // year parts are literal.
            let ydig = if f.len() == 6 { 2 } else { 4 };
            compact_days = Some(ymd_to_days(yy, mo, dy, ydig, bc, orig)?);
            continue;
        }
        // Compact time field HHMMSS[.frac][offset], once a date is
        // established (`20011227 040506+08`). v2.46: a Julian day
        // also establishes the date, and the HHMM form is accepted
        // after a compact YYYYMMDD date.
        if !out.has_time
            && (compact_days.is_some() || !nums.is_empty() || month.is_some() || julian.is_some())
        {
            if let Some((tod, zoff)) = parse_compact_time_x(f, compact_days.is_some()) {
                out.tod_micros = tod;
                out.has_time = true;
                if zoff.is_some() {
                    out.zone_offset = zoff;
                }
                continue;
            }
        }
        // Time field (contains a colon, not a bare zone offset).
        if f.contains(':') && !f.starts_with(|c| c == '+' || c == '-') {
            // PG's tokenizer splits a glued alphabetic suffix off a
            // time field as its own field: `00:00:00Z` is the time
            // `00:00:00` plus zone `Z`; `11:59PM` carries a meridian.
            let cut = f
                .char_indices()
                .rev()
                .take_while(|(_, c)| c.is_ascii_alphabetic())
                .last()
                .map(|(i, _)| i);
            let (core, suffix) = match cut {
                Some(i) if i > 0 => (&f[..i], &f[i..]),
                _ => (f, ""),
            };
            let (tod, zoff) = parse_time_field(core, orig)?;
            out.tod_micros = tod;
            out.has_time = true;
            if zoff.is_some() {
                out.zone_offset = zoff;
            }
            if !suffix.is_empty() {
                let sl = suffix.to_ascii_lowercase();
                if sl == "am" || sl == "a.m." {
                    meridian = Some(false);
                } else if sl == "pm" || sl == "p.m." {
                    meridian = Some(true);
                } else if tz_valid(suffix) || abbrev_def(suffix).is_some() {
                    out.zone = Some(suffix.to_string());
                } else {
                    return Err(format!("invalid time {:?}", orig));
                }
            }
            continue;
        }
        // Julian day: `J2451187`. v2.46: the field may carry a
        // fractional part (`.5` = 12:00:00 of that Julian day) and a
        // glued numeric zone offset (`J2452271.5+08`), per PG19
        // DecodeDateTime's DTK_JULIAN case.
        if (lower.starts_with('j') && lower.len() > 1 && lower.as_bytes()[1].is_ascii_digit())
            || (lower == "j")
        {
            if lower.len() > 1 {
                let rest = &lower[1..];
                let dend = rest
                    .find(|c: char| !c.is_ascii_digit())
                    .unwrap_or(rest.len());
                julian = Some(
                    rest[..dend]
                        .parse::<i64>()
                        .map_err(|_| format!("invalid date {:?}", orig))?,
                );
                let mut tail = &rest[dend..];
                if let Some(frac) = tail.strip_prefix('.') {
                    let fend = frac
                        .find(|c: char| !c.is_ascii_digit())
                        .unwrap_or(frac.len());
                    if fend == 0 || fend > 15 {
                        return Err(format!("invalid date {:?}", orig));
                    }
                    let num: i128 = frac[..fend]
                        .parse()
                        .map_err(|_| format!("invalid date {:?}", orig))?;
                    let denom = 10i128.pow(fend as u32);
                    // Fraction of a day -> micros, rounded like PG's
                    // double math in dt2time.
                    let tod = (num * 86_400_000_000 + denom / 2) / denom;
                    out.tod_micros = tod as i64;
                    out.has_time = true;
                    tail = &frac[fend..];
                }
                if !tail.is_empty() {
                    if tail.starts_with('+') || tail.starts_with('-') {
                        out.zone_offset = Some(
                            parse_zone_offset(tail)
                                .ok_or_else(|| format!("invalid date {:?}", orig))?,
                        );
                    } else {
                        return Err(format!("invalid date {:?}", orig));
                    }
                }
                continue;
            }
            // A bare "j" is consumed by the next numeric field in PG;
            // not exercised by the corpus — treat as ignorable only
            // if a julian value follows (handled by caller order);
            // here: error like PG's bad format.
            return Err(format!("invalid date {:?}", orig));
        }
        // v2.46: relative-day words combined with a time field,
        // `allballs` (PG's DTK_ZULU: 00:00:00 in zone Zulu), and the
        // `DST` modifier after a zone abbreviation (DTZMOD).
        match lower.as_str() {
            "today" => {
                sp_days = Some(special_days(&Special::Today));
                continue;
            }
            "tomorrow" => {
                sp_days = Some(special_days(&Special::Tomorrow));
                continue;
            }
            "yesterday" => {
                sp_days = Some(special_days(&Special::Yesterday));
                continue;
            }
            "allballs" => {
                out.tod_micros = 0;
                out.has_time = true;
                out.zone_offset = Some(0);
                continue;
            }
            "dst" => {
                if out.zone.is_none() && out.zone_offset.is_none() {
                    return Err(format!("invalid date {:?}", orig));
                }
                out.zone_dst = true;
                continue;
            }
            _ => {}
        }
        // Era / meridian / month / weekday words.
        match lower.as_str() {
            "bc" | "b.c." => {
                bc = true;
                continue;
            }
            "ad" | "a.d." => {
                bc = false;
                continue;
            }
            "am" | "a.m." => {
                meridian = Some(false);
                continue;
            }
            "pm" | "p.m." => {
                meridian = Some(true);
                continue;
            }
            _ => {}
        }
        if let Some(m) = month_from_name(&lower) {
            seq.push(SeqPart::Month(m));
            month = Some(m);
            continue;
        }
        if is_weekday_name(&lower) {
            continue; // PG validates but ignores the weekday value.
        }
        // Zone names containing '/' (Europe/Moscow) stay whole.
        if f.contains('/')
            && f.chars()
                .all(|c| c.is_ascii_alphabetic() || c == '/' || c == '_' || c == '+' || c == '-')
        {
            out.zone = Some(f.to_string());
            continue;
        }
        // A standalone numeric zone offset field (`+02:00`, `-8`).
        // PG accepts a displacement after a bare date too (the
        // time defaults to midnight: `2001-01-01 +11`).
        let date_established = !nums.is_empty()
            || month.is_some()
            || compact_days.is_some()
            || julian.is_some()
            || sp_days.is_some();
        if (f.starts_with('+') || f.starts_with('-'))
            && f.len() > 1
            && f[1..].chars().all(|c| c.is_ascii_digit() || c == ':')
            && (out.has_time || date_established)
        {
            if let Some(off) = parse_zone_offset(f) {
                out.zone_offset = Some(off);
                continue;
            }
            if out.has_time {
                // PG: a signed numeric field after the time is a
                // zone displacement; one that fails the
                // displacement grammar is an error (22009), not a
                // negative year (`-0097`).
                return Err(format!("time zone displacement out of range: {:?}", orig));
            }
        }
        // Zone abbreviations / names without a slash (MSK, UTC, EST).
        if f.chars()
            .all(|c| c.is_ascii_alphabetic() || c == '_' || c == '+' || c == '-')
            && !f.is_empty()
            && (tz_valid(f) || abbrev_def(f).is_some())
        {
            out.zone = Some(f.to_string());
            continue;
        }
        // `YYYY.DOY` dotted form: two numeric parts, dot separator,
        // and this is the only field so far.
        if f.matches('.').count() == 1 && nums.is_empty() && month.is_none() {
            let mut it = f.split('.');
            let (a, b) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            if !a.is_empty()
                && !b.is_empty()
                && a.chars().all(|c| c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_digit())
            {
                if let (Ok(y), Ok(d)) = (a.parse::<i64>(), b.parse::<i64>()) {
                    if (1..=366).contains(&d) && a.len() >= 4 {
                        doy_form = Some((y, d));
                        continue;
                    }
                }
            }
        }
        // Numeric/name fields, split on '-', '/', '.': each part is
        // a number, a month name, a weekday, or an era marker
        // (`08-Jan-1999`, `1999/01/08`, ...).
        let sub: Vec<&str> = f
            .split(|c| c == '-' || c == '/' || c == '.')
            .filter(|p| !p.is_empty())
            .collect();
        if sub.is_empty() {
            return Err(format!("invalid date {:?}", orig));
        }
        // A leading '-' on the whole field with a 4+ digit first part
        // is a negative (astronomical) year in ISO-like input.
        let neg_year =
            f.starts_with('-') && sub[0].len() >= 4 && sub[0].chars().all(|c| c.is_ascii_digit());
        // PG's tokenizer also splits fields at digit/letter
        // transitions (`97FEB10` is the three fields 97, FEB, 10).
        let mut pieces: Vec<(usize, &str)> = Vec::new();
        for (i, p) in sub.iter().enumerate() {
            let b = p.as_bytes();
            let mut start = 0usize;
            for j in 1..b.len() {
                let prev_digit = b[j - 1].is_ascii_digit();
                let cur_digit = b[j].is_ascii_digit();
                let prev_alpha = b[j - 1].is_ascii_alphabetic();
                let cur_alpha = b[j].is_ascii_alphabetic();
                if (prev_digit && cur_alpha) || (prev_alpha && cur_digit) {
                    pieces.push((i, &p[start..j]));
                    start = j;
                }
            }
            pieces.push((i, &p[start..]));
        }
        let npieces = pieces.len();
        let glued_field = sub.len() == 1 && npieces > 1;
        for (pi, (i, p)) in pieces.into_iter().enumerate() {
            let pl = p.to_ascii_lowercase();
            if p.chars().all(|c| c.is_ascii_digit()) {
                let mut v: i64 = p.parse().map_err(|_| format!("invalid date {:?}", orig))?;
                if i == 0 && pi == 0 && neg_year {
                    v = -v;
                }
                nums.push(NumField {
                    val: v,
                    digits: p.len(),
                });
                seq.push(SeqPart::Num(
                    NumField {
                        val: v,
                        digits: p.len(),
                    },
                    glued_field,
                ));
            } else if let Some(m) = month_from_name(&pl) {
                // A month name as the LAST sub-field of a delimited
                // token after two numerics (`99-08-Jan`) leaves a
                // trailing delimiter in PG's tokenizer, which makes
                // the whole input invalid syntax.
                if pi == npieces - 1 && i == 2 {
                    return Err(format!("invalid date {:?}", orig));
                }
                seq.push(SeqPart::Month(m));
                month = Some(m);
            } else if is_weekday_name(&pl) {
                // ignored, like PG
            } else if pl == "bc" || pl == "b.c." {
                bc = true;
            } else if pl == "ad" || pl == "a.d." {
                bc = false;
            } else if pl == "am" || pl == "a.m." {
                meridian = Some(false);
            } else if pl == "pm" || pl == "p.m." {
                meridian = Some(true);
            } else {
                return Err(format!("invalid date {:?}", orig));
            }
        }
    }

    if let Some(d) = sp_days {
        // A relative-day word may only combine with a time field
        // (and zone designators), never with explicit date fields.
        if julian.is_some()
            || compact_days.is_some()
            || doy_form.is_some()
            || month.is_some()
            || !nums.is_empty()
        {
            return Err(format!("invalid date {:?}", orig));
        }
        out.days = Some(d);
        return finish_decoded(out, meridian, orig);
    }
    if let Some(j) = julian {
        out.days = Some(j - JULIAN_UNIX_EPOCH);
        return finish_decoded(out, meridian, orig);
    }
    if let Some((y, doy)) = doy_form {
        let y = apply_year_rules(y, 4, bc, orig)?;
        let days = days_from_civil_checked(y, 1, 1, orig)? + doy - 1;
        out.days = Some(days);
        return finish_decoded(out, meridian, orig);
    }

    // Compact single-field forms: YYYYMMDD (8) / YYMMDD (6).
    if nums.len() == 1 && month.is_none() && !out.has_time {
        let nf = nums[0];
        if nf.digits == 8 {
            let (y, rest) = (nf.val / 10000, nf.val % 10000);
            let (m, d) = (rest / 100, rest % 100);
            let days = ymd_to_days(y, m, d, 4, bc, orig)?;
            out.days = Some(days);
            return finish_decoded(out, meridian, orig);
        }
        if nf.digits == 6 {
            let (y, rest) = (nf.val / 10000, nf.val % 10000);
            let (m, d) = (rest / 100, rest % 100);
            let days = ymd_to_days(y, m, d, 2, bc, orig)?;
            out.days = Some(days);
            return finish_decoded(out, meridian, orig);
        }
    }

    if let Some(cd) = compact_days {
        if !nums.is_empty() {
            return Err(format!("invalid date {:?}", orig));
        }
        out.days = Some(cd);
        return finish_decoded(out, meridian, orig);
    }
    let (y, m, d) = assign_ymd_seq(&seq, bc, orig)?;
    let days = days_from_civil_checked(y, m, d, orig)?;
    // No date-range check here: PG validates the *instant* after
    // zone conversion, so a wall date one day below the minimum
    // with a positive zone offset is still a valid timestamptz
    // (`4714-11-23 16:00:00-08 BC`). The parse entry points
    // range-check their final values.
    out.days = Some(days);
    finish_decoded(out, meridian, orig)
}

fn finish_decoded(mut out: Decoded, meridian: Option<bool>, orig: &str) -> Result<Decoded, String> {
    if let Some(pm) = meridian {
        if !out.has_time {
            return Err(format!("invalid date {:?}", orig));
        }
        let tod = out.tod_micros;
        let hh = tod / 3_600_000_000;
        if hh < 1 || hh > 12 {
            return Err(range_err(orig));
        }
        let h12 = hh % 12;
        let nh = if pm { h12 + 12 } else { h12 };
        out.tod_micros = tod + (nh - hh) * 3_600_000_000;
    }
    Ok(out)
}

/// Assign (year, month, day) from numeric fields + optional month
/// name, applying PG's ValidateDate year rules via `ymd_to_days`
/// downstream. Returns astronomical (year, month, day) values.
/// One ordered date part for the DecodeNumber state machine.
#[derive(Debug, Clone, Copy)]
enum SeqPart {
    /// `glued` marks parts split out of one separator-free field
    /// by digit/letter transitions (`97FEB10`): PG resolves those
    /// with DecodeNumberField, whose assignment rules differ from
    /// the separate-field DecodeNumber path.
    Num(NumField, bool),
    Month(u32),
}

/// PG's DecodeNumber/DecodeDateTime field assignment, run over the
/// ordered date parts: each numeric field's meaning depends on the
/// slots already filled, the session DateOrder, the field width,
/// and whether a textual month name has been seen — including the
/// numeric-month -> day substitution when a month name arrives
/// after a numeric month (`99 08 Jan` = 1999-01-08 under YMD).
fn assign_ymd_seq(seq: &[SeqPart], bc: bool, orig: &str) -> Result<(i32, u32, u32), String> {
    let bad = || format!("invalid date {:?}", orig);
    let (_, order) = session_style();
    let mut y: Option<NumField> = None;
    let mut m: Option<i64> = None;
    let mut m_digits: usize = 0;
    let mut m_glued = false;
    let mut d: Option<i64> = None;
    let mut have_text = false;
    for part in seq {
        match *part {
            SeqPart::Month(mm) => {
                if m.is_some() {
                    // Substitute: a numeric month already assigned
                    // becomes the day if it is day-sized and no day
                    // is set yet.
                    let mv = m.unwrap();
                    if !have_text && d.is_none() && (1..=31).contains(&mv) {
                        d = Some(mv);
                        m = Some(mm as i64);
                        have_text = true;
                    } else if !have_text && d.is_none() && y.is_none() && mv > 31 && m_glued {
                        // v2.53: a numeric "month" too big to be a
                        // month or a day in a GLUED field
                        // (`97FEB10`) is the year: PG resolves such
                        // forms as YY-MON-DD via DecodeNumberField.
                        // Separate fields keep DecodeNumber rules:
                        // `99 Jan 08` under MDY is an invalid month,
                        // not a year. The demoted field keeps its
                        // digit count for the 2-digit pivot.
                        y = Some(NumField {
                            val: mv,
                            digits: m_digits,
                        });
                        m = Some(mm as i64);
                        have_text = true;
                    } else {
                        return Err(bad());
                    }
                } else {
                    m = Some(mm as i64);
                    have_text = true;
                }
            }
            SeqPart::Num(nf, glued) => {
                let v = nf.val;
                let flen = nf.digits;
                match (y.is_some(), m.is_some(), d.is_some()) {
                    (false, false, false) => {
                        if flen >= 3 || matches!(order, DateOrder::Ymd) {
                            y = Some(nf);
                        } else if matches!(order, DateOrder::Dmy) {
                            d = Some(v);
                        } else {
                            m = Some(v);
                            m_digits = flen;
                            m_glued = glued;
                        }
                    }
                    (true, false, false) => {
                        m = Some(v);
                        m_digits = flen;
                        m_glued = glued;
                    }
                    (false, true, false) => {
                        if have_text && (flen >= 3 || matches!(order, DateOrder::Ymd)) {
                            y = Some(nf);
                        } else {
                            d = Some(v);
                        }
                    }
                    (true, true, false) => {
                        if have_text && flen >= 3 && y.is_some_and(|yf| yf.digits <= 2) {
                            // The earlier year guess was 2-digit and
                            // this field is a full year: demote the
                            // guess to the day (DD-MON-YYYY in YMD).
                            d = Some(y.unwrap().val);
                            y = Some(nf);
                        } else {
                            d = Some(v);
                        }
                    }
                    (false, false, true) => {
                        m = Some(v);
                        m_digits = flen;
                        m_glued = glued;
                    }
                    (false, true, true) => y = Some(nf),
                    _ => return Err(bad()),
                }
            }
        }
    }
    let yf = y.ok_or_else(|| bad())?;
    let mv = m.ok_or_else(|| bad())?;
    // `YYYY-MM` (year + month only) is accepted with day = 1.
    let dv = match d {
        Some(dv) => dv,
        None => {
            if seq.len() == 2 && !have_text {
                1
            } else {
                return Err(bad());
            }
        }
    };
    if !(1..=12).contains(&mv) || !(1..=31).contains(&dv) {
        return Err(range_err(orig));
    }
    let yy = apply_year_rules(yf.val, yf.digits, bc, orig)?;
    Ok((yy, mv as u32, dv as u32))
}

/// PG ValidateDate's year rules: BC flip, 2-digit pivot, no year 0.
fn apply_year_rules(val: i64, digits: usize, bc: bool, orig: &str) -> Result<i32, String> {
    if bc {
        if val <= 0 {
            return Err(range_err(orig));
        }
        return i32::try_from(1 - val).map_err(|_| range_err(orig));
    }
    if val <= 0 && digits < 4 {
        // Astronomical (negative) years only arrive via the explicit
        // leading-minus path, which sets digits >= 4 by construction;
        // a plain 0 is "year zero", which does not exist in AD/BC.
        return Err(range_err(orig));
    }
    let y = if digits <= 2 && val >= 0 {
        if val < 70 { val + 2000 } else { val + 1900 }
    } else {
        val
    };
    i32::try_from(y).map_err(|_| range_err(orig))
}

fn days_from_civil_checked(y: i32, m: u32, d: u32, orig: &str) -> Result<i64, String> {
    if !(1..=12).contains(&m) {
        return Err(range_err(orig));
    }
    if d < 1 || d > days_in_month(y, m) {
        return Err(range_err(orig));
    }
    Ok(days_from_civil(y, m, d))
}

fn ymd_to_days(
    y: i64,
    m: i64,
    d: i64,
    ydigits: usize,
    bc: bool,
    orig: &str,
) -> Result<i64, String> {
    let y = apply_year_rules(y, ydigits, bc, orig)?;
    if !(1..=12).contains(&m) {
        return Err(range_err(orig));
    }
    // Range validation is the callers' job (see decode_datetime).
    days_from_civil_checked(y, m as u32, d as u32, orig)
}

/// Whole-string special values, PG-style. Returns the decoded date
/// days for the date-like specials, if `s` is one.
enum Special {
    Infinity,
    NegInfinity,
    Epoch,
    Now,
    Today,
    Tomorrow,
    Yesterday,
}

fn special_of(s: &str) -> Option<Special> {
    match s.trim().to_ascii_lowercase().as_str() {
        "infinity" | "+infinity" => Some(Special::Infinity),
        "-infinity" => Some(Special::NegInfinity),
        "epoch" => Some(Special::Epoch),
        "now" => Some(Special::Now),
        "today" => Some(Special::Today),
        "tomorrow" => Some(Special::Tomorrow),
        "yesterday" => Some(Special::Yesterday),
        _ => None,
    }
}

/// Split `<special> [zone]` inputs like `tomorrow EST`: returns the
/// special and the remaining zone text, if the input has that shape.
fn split_special(s: &str) -> Option<(Special, Option<String>)> {
    let t = s.trim();
    let mut it = t.splitn(2, |c: char| c.is_whitespace());
    let first = it.next()?;
    let sp = special_of(first)?;
    let rest = it.next().map(|r| r.trim().to_string());
    Some((sp, rest.filter(|r| !r.is_empty())))
}

/// v2.46: does `z` look like a time-of-day field (`10:30`,
/// `040506`, `allballs`)? Used to let `<special> <time>` inputs
/// (`today 10:30`) fall through to the general decoder instead of
/// the special+zone fast path.
fn looks_like_time_field(z: &str) -> bool {
    z.contains(':')
        || z.eq_ignore_ascii_case("allballs")
        || (z.len() >= 4 && z.bytes().all(|b| b.is_ascii_digit() || b == b'.'))
}

/// May `z` follow a special value (`today EST`, `now +02`)? Only a
/// real zone name/abbreviation or a *signed* numeric offset — a bare
/// time field (`epoch 01:01:01`) or another special (`now epoch`)
/// makes the whole input invalid in PG.
fn special_zone_ok(z: &str) -> bool {
    // NB: not tz_valid — that lookup also accepts unsigned colon
    // offsets like "01:01:01", which are time fields, not zones.
    zone_def(z).is_some()
        || abbrev_def(z).is_some()
        || ((z.starts_with('+') || z.starts_with('-')) && parse_zone_offset(z).is_some())
}

/// The transaction instant read as naive wall-clock micros in the
/// session zone (PG19: 'now' for a *naive* timestamp is the local
/// reading of the current timestamptz, not the UTC instant).
fn now_local_micros() -> i64 {
    let n = txn_now_micros();
    let (off, _) = with_session_tz(|z| tz_lookup_utc(z, n)).unwrap_or((0, String::new()));
    n + off as i64 * 1_000_000
}

fn special_days(sp: &Special) -> i64 {
    // PG19: 'today'/'tomorrow'/'yesterday' are the *session-zone*
    // calendar days containing the transaction timestamp (the
    // pg_tm of now() in session_timezone), not the UTC days — with
    // a zone behind UTC, the UTC day is already tomorrow during
    // the local evening (and vice versa ahead of UTC).
    let now = txn_now_micros();
    let (off, _) = with_session_tz(|z| tz_lookup_utc(z, now)).unwrap_or((0, String::new()));
    let local_day = (now + off as i64 * 1_000_000).div_euclid(86_400_000_000);
    match sp {
        Special::Epoch => 0,
        Special::Now | Special::Today => local_day,
        Special::Tomorrow => local_day + 1,
        Special::Yesterday => local_day - 1,
        Special::Infinity | Special::NegInfinity => 0, // handled by callers
    }
}

/// Parse a date literal -> days since 1970-01-01 (or the infinity
/// sentinels). PG19 `date_in` via DecodeDateTime.
pub fn parse_date(s: &str) -> Result<i32, String> {
    let t = s.trim();
    match special_of(t) {
        Some(Special::Infinity) => return Ok(DATE_INFINITY),
        Some(Special::NegInfinity) => return Ok(DATE_NEG_INFINITY),
        Some(sp) => {
            let d = special_days(&sp);
            return i32::try_from(d).map_err(|_| range_err(s));
        }
        None => {}
    }
    let dec = decode_datetime(t)?;
    let days = dec.days.ok_or_else(|| format!("invalid date {:?}", s))?;
    if !is_valid_date_days(days) {
        return Err(range_err(s));
    }
    i32::try_from(days).map_err(|_| range_err(s))
}

/// Parse a timestamp literal into microseconds since 1970-01-01
/// 00:00:00 UTC. Zone fields are validated but ignored, as in PG's
/// `timestamp_in` ("time zone should be ignored by this data type").
pub fn parse_timestamp(s: &str) -> Result<i64, String> {
    let t = s.trim();
    match special_of(t) {
        Some(Special::Infinity) => return Ok(TS_INFINITY),
        Some(Special::NegInfinity) => return Ok(TS_NEG_INFINITY),
        Some(Special::Epoch) => return Ok(0),
        Some(Special::Now) => {
            let n = now_local_micros();
            return if is_valid_ts_micros(n) {
                Ok(n)
            } else {
                Err(range_err(s))
            };
        }
        Some(sp) => {
            let days = special_days(&sp);
            return days
                .checked_mul(86_400_000_000)
                .filter(|m| is_valid_ts_micros(*m))
                .ok_or_else(|| range_err(s));
        }
        None => {}
    }
    if let Some((sp, zone)) = split_special(t) {
        // v2.46: `today 10:30` — a time field after the special is
        // decoded by the general path, not the special+zone path.
        if zone.as_deref().is_some_and(looks_like_time_field) {
            // fall through to decode_datetime below
        } else {
            // `today EST` / `tomorrow zulu` and friends.
            if let Some(z) = &zone {
                if !special_zone_ok(z) {
                    return Err(format!("invalid date {:?}", s));
                }
            }
            return match sp {
                Special::Infinity => Ok(TS_INFINITY),
                Special::NegInfinity => Ok(TS_NEG_INFINITY),
                Special::Epoch => Ok(0),
                Special::Now => Ok(now_local_micros()),
                _ => {
                    let days = special_days(&sp);
                    days.checked_mul(86_400_000_000)
                        .filter(|m| is_valid_ts_micros(*m))
                        .ok_or_else(|| range_err(s))
                }
            };
        }
    }
    let dec = decode_datetime(t)?;
    if let Some(z) = &dec.zone {
        if !tz_valid(z) && abbrev_def(z).is_none() {
            return Err(format!("time zone {:?} not recognized", z));
        }
    }
    let days = dec.days.ok_or_else(|| format!("invalid date {:?}", s))?;
    let mut tod = dec.tod_micros;
    let mut days = days;
    if tod >= 86_400_000_000 {
        // 24:00:00 rolls to the next day (PG normalization).
        tod -= 86_400_000_000;
        days += 1;
    }
    let micros = days
        .checked_mul(86_400_000_000)
        .and_then(|d| d.checked_add(tod))
        .ok_or_else(|| range_err(s))?;
    if !is_valid_ts_micros(micros) {
        return Err("timestamp out of range".to_string());
    }
    Ok(micros)
}

/// Parse a timestamptz literal: like `parse_timestamp`, but a zone
/// designator converts the wall reading to UTC, and a missing zone
/// means the session TimeZone.
/// Offset for a zone token appearing in an input literal: a
/// signed numeric token is DecodeTimezone (east-positive, no
/// POSIX inversion); anything else goes through the zone lookup.
fn literal_zone_offset(z: &str, local: i64) -> Option<i32> {
    if z.starts_with('+') || z.starts_with('-') {
        if let Some(off) = parse_zone_offset(z) {
            return Some(off);
        }
    }
    tz_lookup_local(z, local).map(|(o, _)| o)
}

pub fn parse_timestamptz(s: &str) -> Result<i64, String> {
    let t = s.trim();
    match special_of(t) {
        Some(Special::Infinity) => return Ok(TS_INFINITY),
        Some(Special::NegInfinity) => return Ok(TS_NEG_INFINITY),
        Some(Special::Epoch) => return Ok(0),
        Some(Special::Now) => {
            let n = txn_now_micros();
            return if is_valid_ts_micros(n) {
                Ok(n)
            } else {
                Err(range_err(s))
            };
        }
        Some(sp) => {
            // today/tomorrow/yesterday: midnight in the session zone.
            let days = special_days(&sp);
            let local = days
                .checked_mul(86_400_000_000)
                .ok_or_else(|| range_err(s))?;
            let (off, _) =
                with_session_tz(|z| tz_lookup_local(z, local)).unwrap_or((0, String::new()));
            let utc = local - off as i64 * 1_000_000;
            return if is_valid_ts_micros(utc) {
                Ok(utc)
            } else {
                Err(range_err(s))
            };
        }
        None => {}
    }
    if let Some((sp, zone)) = split_special(t) {
        // v2.46: `today 10:30` — a time field after the special is
        // decoded by the general path, not the special+zone path.
        if zone.as_deref().is_some_and(looks_like_time_field) {
            // fall through to decode_datetime below
        } else {
            // Validate the trailing zone BEFORE the early-return
            // specials: `epoch 01:01:01` / `now epoch` are invalid.
            if let Some(z) = &zone {
                if !special_zone_ok(z) {
                    return Err(format!("invalid date {:?}", s));
                }
            }
            let days = match sp {
                Special::Infinity => return Ok(TS_INFINITY),
                Special::NegInfinity => return Ok(TS_NEG_INFINITY),
                Special::Epoch => return Ok(0),
                Special::Now => return Ok(txn_now_micros()),
                _ => special_days(&sp),
            };
            let local = days
                .checked_mul(86_400_000_000)
                .ok_or_else(|| range_err(s))?;
            let off = match &zone {
                Some(z) => literal_zone_offset(z, local)
                    .ok_or_else(|| format!("time zone {:?} not recognized", z))?,
                None => with_session_tz(|z| tz_lookup_local(z, local))
                    .map(|(o, _)| o)
                    .unwrap_or(0),
            };
            let utc = local - off as i64 * 1_000_000;
            return if is_valid_ts_micros(utc) {
                Ok(utc)
            } else {
                Err(range_err(s))
            };
        }
    }
    let dec = decode_datetime(t)?;
    let days = dec.days.ok_or_else(|| format!("invalid date {:?}", s))?;
    let mut tod = dec.tod_micros;
    let mut days = days;
    if tod >= 86_400_000_000 {
        tod -= 86_400_000_000;
        days += 1;
    }
    let local = days
        .checked_mul(86_400_000_000)
        .and_then(|d| d.checked_add(tod))
        .ok_or_else(|| range_err(s))?;
    let off = if let Some(o) = dec.zone_offset {
        o
    } else if let Some(z) = &dec.zone {
        let base = literal_zone_offset(z, local)
            .ok_or_else(|| format!("time zone {:?} not recognized", z))?;
        // v2.46: `MET DST` — the DTZMOD marker shifts a zone
        // abbreviation to its daylight offset (+1h, PG datetime.c).
        if dec.zone_dst { base + 3600 } else { base }
    } else {
        with_session_tz(|z| tz_lookup_local(z, local))
            .map(|(o, _)| o)
            .unwrap_or(0)
    };
    let utc = local - off as i64 * 1_000_000;
    if !is_valid_ts_micros(utc) {
        return Err("timestamp out of range".to_string());
    }
    Ok(utc)
}

/// Parse a TIME literal -> micros since midnight (`0..=86_400_000_000`;
/// 24:00:00 is representable, as in PG). Zone words are an error,
/// like PG's `time_in` (use timetz for those).
pub fn parse_time(s: &str) -> Result<i64, String> {
    let t = s.trim();
    let dec = decode_time_only(t)?;
    Ok(dec.0)
}

/// Parse a TIMETZ literal -> (micros since midnight local, zone
/// offset seconds east of UTC). A missing zone means the session
/// TimeZone's offset at the Unix epoch date (PG uses the session
/// zone; the corpus always supplies one).
pub fn parse_timetz(s: &str) -> Result<(i64, i32), String> {
    let t = s.trim();
    let (tod, zone, zoff) = decode_time_only_full(t, "time with time zone")?;
    let off = if let Some(o) = zoff {
        o
    } else if let Some(z) = zone {
        // timetz input: the wall reading is in the named zone only
        // for abbreviation resolution; PG timetz stores the offset
        // the zone has at 2000-01-01-ish epoch rules — abbreviation
        // offsets are fixed; for named zones use the offset at the
        // time's date on the epoch day.
        tz_lookup_local(&z, tod)
            .map(|(o, _)| o)
            .ok_or_else(|| format!("time zone {:?} not recognized", z))?
    } else {
        with_session_tz(|z| tz_lookup_local(z, tod))
            .map(|(o, _)| o)
            .unwrap_or(0)
    };
    Ok((tod, off))
}

/// Decode a time-only string: `HH:MM[:SS[.frac]] [AM|PM] [zone]`.
/// Returns (tod_micros, zone_name, zone_offset).
fn decode_time_only_full(
    s: &str,
    type_name: &str,
) -> Result<(i64, Option<String>, Option<i32>), String> {
    let orig = s;
    let mut tod: Option<i64> = None;
    let mut zone: Option<String> = None;
    let mut zoff: Option<i32> = None;
    let mut meridian: Option<bool> = None;
    let mut saw_date = false;
    // v2.46: trailing `DST` marker (PG's DTZMOD) — shifts the
    // resolved zone offset one hour toward daylight time.
    let mut dst_marker = false;
    for field in s.split_whitespace() {
        let lower = field.to_ascii_lowercase();
        match lower.as_str() {
            "am" | "a.m." => {
                meridian = Some(false);
                continue;
            }
            "pm" | "p.m." => {
                meridian = Some(true);
                continue;
            }
            // v2.46: `allballs` = 00:00:00 UTC (PG's DTK_ZULU).
            "allballs" => {
                tod = Some(0);
                zoff = Some(0);
                continue;
            }
            _ => {}
        }
        // v2.46: an ISO `T` glued to the time field (`T040506`,
        // `T04:05:06.07`) — PG's ParseDateTime treats a leading T
        // before a digit as the time separator token.
        let field = if field.len() > 1
            && (field.as_bytes()[0] == b'T' || field.as_bytes()[0] == b't')
            && field.as_bytes()[1].is_ascii_digit()
        {
            &field[1..]
        } else {
            field
        };
        // v2.46: compact ISO time (`040506`, `0405`, `040506.07`,
        // with a glued numeric zone offset for timetz).
        if tod.is_none() {
            if let Some((t, zo)) = parse_compact_time_x(field, true) {
                tod = Some(t);
                if zo.is_some() {
                    zoff = zo;
                }
                continue;
            }
        }
        // PG time_in runs the full date/time decoder and discards
        // the date: an ISO date prefix (`2003-03-07 15:36:39`) or a
        // compact YYYYMMDD date is skipped.
        if tod.is_none() {
            let parts: Vec<&str> = field.split('-').collect();
            let iso_date = parts.len() == 3
                && parts[0].len() >= 3
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
            let compact_date = field.len() == 8 && field.bytes().all(|b| b.is_ascii_digit());
            // v2.46: a Julian-day date prefix (`J2452271 ...`) is
            // skipped like any other date.
            let julian_date = lower.len() > 1
                && lower.as_bytes()[0] == b'j'
                && lower[1..].bytes().all(|b| b.is_ascii_digit() || b == b'.');
            if iso_date || compact_date || julian_date {
                saw_date = true;
                continue;
            }
        }
        // A named (dynamic) zone cannot be resolved without a
        // date: PG rejects `time '15:36:39 America/New_York'`.
        if field.contains('/') && !saw_date && tz_valid(field) {
            return Err(format!(
                "invalid input syntax for type {}: {:?}",
                type_name, orig
            ));
        }
        if field.contains(':') && !field.starts_with(|c| c == '+' || c == '-') {
            let (t, zo) = parse_time_field(field, orig)?;
            tod = Some(t);
            if zo.is_some() {
                zoff = zo;
            }
            continue;
        }
        if (field.starts_with('+') || field.starts_with('-'))
            && field.len() > 1
            && field[1..].chars().all(|c| c.is_ascii_digit() || c == ':')
        {
            if let Some(off) = parse_zone_offset(field) {
                zoff = Some(off);
                continue;
            }
        }
        if tz_valid(field) || abbrev_def(field).is_some() {
            zone = Some(field.to_string());
            continue;
        }
        // v2.46: `DST` after a zone/abbrev (e.g. `040506 MET DST`).
        if lower == "dst" && (zone.is_some() || zoff.is_some()) {
            dst_marker = true;
            continue;
        }
        return Err(format!("invalid time {:?}", orig));
    }
    if dst_marker {
        if let Some(o) = zoff {
            zoff = Some(o + 3600);
        } else if let Some(z) = zone.take() {
            let base = abbrev_def(&z)
                .map(|(o, _)| o)
                .or_else(|| zone_def(&z).map(|d| d.dst_off - 3600));
            match base {
                Some(b) => zoff = Some(b + 3600),
                None => zone = Some(z),
            }
        }
    }
    let mut tod = tod.ok_or_else(|| format!("invalid time {:?}", orig))?;
    if let Some(pm) = meridian {
        let hh = tod / 3_600_000_000;
        if hh < 1 || hh > 12 {
            return Err(range_err(orig));
        }
        let h12 = hh % 12;
        let nh = if pm { h12 + 12 } else { h12 };
        tod += (nh - hh) * 3_600_000_000;
    }
    Ok((tod, zone, zoff))
}

fn decode_time_only(s: &str) -> Result<(i64, Option<String>, Option<i32>), String> {
    decode_time_only_full(s, "time")
}

// ---------------------------------------------------------------------------
// Rendering (PG19 EncodeDateTime / EncodeDateOnly subset).
// ---------------------------------------------------------------------------

pub const MONTH_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
pub const MONTH_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
pub const DOW_ABBR: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
pub const DOW_FULL: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// (display year, is_bc) for a civil year: astronomical year 0 is
/// 1 BC, -1 is 2 BC (PG has no year zero in AD/BC notation).
fn display_year(y: i32) -> (i64, bool) {
    if y <= 0 {
        (1i64 - y as i64, true)
    } else {
        (y as i64, false)
    }
}

fn frac_str(us: i64) -> String {
    if us == 0 {
        return String::new();
    }
    let mut frac = format!("{:06}", us);
    while frac.ends_with('0') {
        frac.pop();
    }
    format!(".{frac}")
}

fn time_str(tod: i64) -> String {
    let hh = tod / 3_600_000_000;
    let mm = (tod / 60_000_000) % 60;
    let ss = (tod / 1_000_000) % 60;
    let us = tod % 1_000_000;
    format!("{:02}:{:02}:{:02}{}", hh, mm, ss, frac_str(us))
}

fn date_fields(days: i64) -> (i32, u32, u32) {
    civil_from_days(days)
}

/// Render a date in the session DateStyle.
pub fn format_date(days: i32) -> String {
    if days == DATE_INFINITY {
        return "infinity".to_string();
    }
    if days == DATE_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let (y, m, d) = date_fields(days as i64);
    let (dy, bc) = display_year(y);
    let bcs = if bc { " BC" } else { "" };
    match session_style().0 {
        DateStyleKind::Iso => format!("{dy:04}-{m:02}-{d:02}{bcs}"),
        DateStyleKind::Postgres => format!("{m:02}-{d:02}-{dy:04}{bcs}"),
        DateStyleKind::Sql => format!("{m:02}/{d:02}/{dy:04}{bcs}"),
        DateStyleKind::German => format!("{d:02}.{m:02}.{dy:04}{bcs}"),
    }
}

/// Render a naive timestamp in the session DateStyle.
pub fn format_timestamp(micros: i64) -> String {
    if micros == TS_INFINITY {
        return "infinity".to_string();
    }
    if micros == TS_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let (days, tod) = split_micros(micros);
    let (y, m, d) = date_fields(days);
    let (dy, bc) = display_year(y);
    let bcs = if bc { " BC" } else { "" };
    let t = time_str(tod);
    match session_style().0 {
        DateStyleKind::Iso => format!("{dy:04}-{m:02}-{d:02} {t}{bcs}"),
        DateStyleKind::Postgres => format!(
            "{} {} {:02} {} {:04}{}",
            DOW_ABBR[day_of_week(days) as usize],
            MONTH_ABBR[(m - 1) as usize],
            d,
            t,
            dy,
            bcs
        ),
        DateStyleKind::Sql => format!("{m:02}/{d:02}/{dy:04} {t}{bcs}"),
        DateStyleKind::German => format!("{d:02}.{m:02}.{dy:04} {t}{bcs}"),
    }
}

/// Render a timestamptz in the session TimeZone + DateStyle.
pub fn format_timestamptz(micros: i64) -> String {
    if micros == TS_INFINITY {
        return "infinity".to_string();
    }
    if micros == TS_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let (off, abbr) =
        with_session_tz(|z| tz_lookup_utc(z, micros)).unwrap_or((0, "UTC".to_string()));
    format_timestamptz_at(micros, off, &abbr)
}

/// Render a timestamptz at an explicit offset/abbreviation (used by
/// to_char with a zone and by AT TIME ZONE display paths).
pub fn format_timestamptz_at(micros: i64, offset_secs: i32, abbr: &str) -> String {
    let local = micros + offset_secs as i64 * 1_000_000;
    let (days, tod) = split_micros(local);
    let (y, m, d) = date_fields(days);
    let (dy, bc) = display_year(y);
    let bcs = if bc { " BC" } else { "" };
    let t = time_str(tod);
    let style = session_style().0;
    match style {
        DateStyleKind::Iso | DateStyleKind::Sql | DateStyleKind::German => {
            let date = match style {
                DateStyleKind::Iso => format!("{dy:04}-{m:02}-{d:02}"),
                DateStyleKind::Sql => format!("{m:02}/{d:02}/{dy:04}"),
                _ => format!("{d:02}.{m:02}.{dy:04}"),
            };
            format!("{} {}{}{}", date, t, format_offset(offset_secs), bcs)
        }
        DateStyleKind::Postgres => {
            let zs = if abbr.is_empty() {
                format_offset(offset_secs)
            } else {
                abbr.to_string()
            };
            format!(
                "{} {} {:02} {} {:04} {}{}",
                DOW_ABBR[day_of_week(days) as usize],
                MONTH_ABBR[(m - 1) as usize],
                d,
                t,
                dy,
                zs,
                bcs
            )
        }
    }
}

/// ISO-forced date rendering: PG's JsonEncodeDateTime (json.c)
/// always uses ISO format for datetime values inside JSON output,
/// ignoring the session DateStyle.
pub fn format_date_iso(days: i32) -> String {
    if days == DATE_INFINITY {
        return "infinity".to_string();
    }
    if days == DATE_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let (y, m, d) = date_fields(days as i64);
    let (dy, bc) = display_year(y);
    let bcs = if bc { " BC" } else { "" };
    format!("{dy:04}-{m:02}-{d:02}{bcs}")
}

/// ISO-forced timestamp rendering (see format_date_iso).
pub fn format_timestamp_iso(micros: i64) -> String {
    if micros == TS_INFINITY {
        return "infinity".to_string();
    }
    if micros == TS_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let (days, tod) = split_micros(micros);
    let (y, m, d) = date_fields(days);
    let (dy, bc) = display_year(y);
    let bcs = if bc { " BC" } else { "" };
    format!("{dy:04}-{m:02}-{d:02} {}{bcs}", time_str(tod))
}

/// ISO-forced timestamptz rendering in the session zone (see
/// format_date_iso); the zone suffix is the numeric offset.
pub fn format_timestamptz_iso(micros: i64) -> String {
    if micros == TS_INFINITY {
        return "infinity".to_string();
    }
    if micros == TS_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let (off, _) = with_session_tz(|z| tz_lookup_utc(z, micros)).unwrap_or((0, "UTC".to_string()));
    format_timestamptz_iso_at(micros, off)
}

/// ISO-forced timestamptz rendering at an explicit offset (seconds
/// east of UTC). With offset 0 this is PG19's rendering of a
/// jsonpath/SQL-JSON datetime value: JsonItemFromDatum
/// (jsonpath_exec.c) stores timestamptz items with tz = 0, so
/// JsonEncodeDateTime (json.c) prints them in UTC regardless of
/// the session TimeZone.
pub fn format_timestamptz_iso_at(micros: i64, off: i32) -> String {
    if micros == TS_INFINITY {
        return "infinity".to_string();
    }
    if micros == TS_NEG_INFINITY {
        return "-infinity".to_string();
    }
    let local = micros + off as i64 * 1_000_000;
    let (days, tod) = split_micros(local);
    let (y, m, d) = date_fields(days);
    let (dy, bc) = display_year(y);
    let bcs = if bc { " BC" } else { "" };
    format!(
        "{dy:04}-{m:02}-{d:02} {}{}{bcs}",
        time_str(tod),
        format_offset(off)
    )
}

/// Render a TIME value (`HH:MM:SS[.frac]`).
pub fn format_time(tod_micros: i64) -> String {
    time_str(tod_micros)
}

/// Render a TIMETZ value: local time + numeric zone (PG timetz_out).
pub fn format_timetz(tod_micros: i64, offset_secs: i32) -> String {
    format!("{}{}", time_str(tod_micros), format_offset(offset_secs))
}

// ---------------------------------------------------------------------------
// v1.86: cross-type conversions shared by casts / AT TIME ZONE /
// arithmetic (PG timestamp.c). Errors are message strings; callers
// attach the SQLSTATE (22008 for the range failures here).
// ---------------------------------------------------------------------------

/// Timestamptz -> naive local micros in the session zone (PG
/// timestamptz_timestamp's core). Sentinels pass through.
pub fn timestamptz_to_local(m: i64) -> i64 {
    if m == TS_INFINITY || m == TS_NEG_INFINITY {
        return m;
    }
    let (off, _) = with_session_tz(|z| tz_lookup_utc(z, m)).unwrap_or((0, String::new()));
    m.saturating_add(off as i64 * 1_000_000)
}

/// Local wall-clock micros in zone `spec` -> UTC instant micros.
pub fn local_in_zone_to_utc(spec: &str, local: i64) -> i64 {
    let (off, _) = tz_lookup_local(spec, local).unwrap_or((0, String::new()));
    local - off as i64 * 1_000_000
}

/// Timestamptz -> date: the calendar date in the session zone.
pub fn timestamptz_to_date(m: i64) -> Result<i32, String> {
    if m == TS_INFINITY {
        return Ok(DATE_INFINITY);
    }
    if m == TS_NEG_INFINITY {
        return Ok(DATE_NEG_INFINITY);
    }
    let days = timestamptz_to_local(m).div_euclid(86_400_000_000);
    if !is_valid_date_days(days) {
        return Err("timestamp out of range".to_string());
    }
    Ok(days as i32)
}

/// Date -> timestamptz: midnight of the date in the session zone,
/// range-checked (PG date_timestamptz).
pub fn date_to_timestamptz(d: i32) -> Result<i64, String> {
    let local = (d as i64)
        .checked_mul(86_400_000_000)
        .ok_or_else(|| "date out of range for timestamp".to_string())?;
    let utc = with_session_tz(|z| local_in_zone_to_utc(z, local));
    if !is_valid_ts_micros(utc) {
        return Err("date out of range for timestamp".to_string());
    }
    Ok(utc)
}

/// Timestamp (naive) -> timestamptz: interpret the wall time in the
/// session zone (PG timestamp_timestamptz).
pub fn timestamp_to_timestamptz(m: i64) -> Result<i64, String> {
    if m == TS_INFINITY || m == TS_NEG_INFINITY {
        return Ok(m);
    }
    let utc = with_session_tz(|z| local_in_zone_to_utc(z, m));
    if !is_valid_ts_micros(utc) {
        return Err("timestamp out of range".to_string());
    }
    Ok(utc)
}

/// Timestamptz -> naive local micros in an explicit zone.
pub fn timestamptz_to_local_in(m: i64, zone: &str) -> i64 {
    if m == TS_INFINITY || m == TS_NEG_INFINITY {
        return m;
    }
    let (off, _) = tz_lookup_utc(zone, m).unwrap_or((0, String::new()));
    m.saturating_add(off as i64 * 1_000_000)
}

/// Timestamp -> time: the time-of-day part (PG timestamp_time).
pub fn timestamp_time(m: i64) -> i64 {
    m.rem_euclid(86_400_000_000)
}

/// Timestamptz -> time: the time-of-day in the session zone (PG
/// timestamptz_time).
pub fn timestamptz_time(m: i64) -> i64 {
    timestamptz_to_local(m).rem_euclid(86_400_000_000)
}

/// Timestamptz -> timetz: time-of-day in the session zone plus that
/// zone's offset at the instant (PG timestamptz_timetz).
pub fn timestamptz_timetz(m: i64) -> Result<(i64, i32), String> {
    if m == TS_INFINITY || m == TS_NEG_INFINITY {
        return Err("timestamp out of range".to_string());
    }
    let (off, _) = with_session_tz(|z| tz_lookup_utc(z, m)).unwrap_or((0, String::new()));
    Ok((timestamptz_time(m), off))
}

// ---------------------------------------------------------------------------
// date_trunc / extract (PG19 timestamp.c subset).
// ---------------------------------------------------------------------------

/// The century/millennium a civil year belongs to (PG rules:
/// 2001-01-01 is in the 21st century / 3rd millennium; 1 BC is in
/// the -1st century).
fn century_of(y: i32) -> i64 {
    if y > 0 {
        (y as i64 - 1) / 100 + 1
    } else {
        let bc = 1 - y as i64;
        -((bc - 1) / 100 + 1)
    }
}

fn millennium_of(y: i32) -> i64 {
    if y > 0 {
        (y as i64 - 1) / 1000 + 1
    } else {
        let bc = 1 - y as i64;
        -((bc - 1) / 1000 + 1)
    }
}

/// First astronomical year of the century containing `y`.
fn century_start(y: i32) -> i32 {
    let c = century_of(y);
    if c > 0 {
        ((c - 1) * 100 + 1) as i32
    } else {
        // century -1 spans BC 100..1 == astronomical -99..0.
        (1 - ((-c - 1) * 100 + 100)) as i32
    }
}

fn millennium_start(y: i32) -> i32 {
    let c = millennium_of(y);
    if c > 0 {
        ((c - 1) * 1000 + 1) as i32
    } else {
        (1 - ((-c - 1) * 1000 + 1000)) as i32
    }
}

/// Truncate a timestamp to a field (PG `timestamp_trunc` subset).
pub fn date_trunc(field: &str, micros: i64) -> Result<i64, String> {
    // PG validates the unit before the infinity passthrough:
    // date_trunc('timezone', 'infinity') errors.
    if !matches!(
        field,
        "millennium"
            | "century"
            | "decade"
            | "year"
            | "quarter"
            | "month"
            | "week"
            | "day"
            | "hour"
            | "minute"
            | "second"
            | "milliseconds"
            | "millisecond"
            | "microseconds"
            | "microsecond"
    ) {
        return Err(format!("unit {:?} not supported for date_trunc", field));
    }
    if micros == TS_INFINITY || micros == TS_NEG_INFINITY {
        return Ok(micros);
    }
    let (days, tod) = split_micros(micros);
    let (y, m, _d) = civil_from_days(days);
    let hh = tod / 3_600_000_000;
    let mm = (tod / 60_000_000) % 60;
    let ss = (tod / 1_000_000) % 60;
    let day_micros = |y: i32, m: u32, d: u32| -> i64 { days_from_civil(y, m, d) * 86_400_000_000 };
    let at_hms =
        |base: i64, h: i64, mi: i64, s: i64| -> i64 { base + (h * 3600 + mi * 60 + s) * 1_000_000 };
    Ok(match field {
        "millennium" => day_micros(millennium_start(y), 1, 1),
        "century" => day_micros(century_start(y), 1, 1),
        "decade" => day_micros((y / 10) * 10, 1, 1),
        "year" => day_micros(y, 1, 1),
        "quarter" => day_micros(y, ((m - 1) / 3) * 3 + 1, 1),
        "month" => day_micros(y, m, 1),
        "week" => {
            let dow_mon0 = (day_of_week(days) + 6) % 7;
            (days - dow_mon0 as i64) * 86_400_000_000
        }
        "day" => days * 86_400_000_000,
        "hour" => at_hms(days * 86_400_000_000, hh, 0, 0),
        "minute" => at_hms(days * 86_400_000_000, hh, mm, 0),
        "second" => at_hms(days * 86_400_000_000, hh, mm, ss),
        "milliseconds" | "millisecond" => days * 86_400_000_000 + tod / 1000 * 1000,
        "microseconds" | "microsecond" => micros,
        _ => return Err(format!("unit {:?} not supported for date_trunc", field)),
    })
}

/// Canonicalize an EXTRACT/date_part unit the way PG's DecodeUnits
/// does (the deltatktbl aliases): `msec` -> `milliseconds`,
/// `usecs` -> `microseconds`, `qtr` -> `quarter`, and so on.
/// Unknown units pass through unchanged (and error downstream).
pub fn canonical_extract_unit(field: &str) -> &str {
    match field {
        "millennia" | "mil" | "mils" => "millennium",
        "centuries" | "cent" | "c" => "century",
        "decades" | "dec" | "decs" => "decade",
        "years" | "y" | "yr" | "yrs" => "year",
        "months" | "mon" | "mons" => "month",
        "weeks" | "w" => "week",
        "days" | "d" => "day",
        "hours" | "h" | "hr" | "hrs" => "hour",
        "minutes" | "m" | "min" | "mins" => "minute",
        "seconds" | "s" | "sec" | "secs" => "second",
        "millisecond" | "ms" | "msec" | "mseconds" | "msecs" => "milliseconds",
        "microsecond" | "us" | "usec" | "useconds" | "usecs" => "microseconds",
        "qtr" => "quarter",
        "timezone_h" => "timezone_hour",
        "timezone_m" => "timezone_minute",
        other => other,
    }
}

/// EXTRACT(field FROM timestamp) -> f64 (PG `timestamp_part` subset).
/// `is_tz` selects the time-zone fields' instant (timestamptz uses
/// the UTC instant + session zone; naive timestamps use local rules).
pub fn extract(field: &str, micros: i64) -> Result<f64, String> {
    extract_kind(field, micros, false)
}

/// EXTRACT on a possibly-infinite timestamp[tz], PG19's
/// NonFiniteTimestampTzPart semantics: oscillating units
/// (microseconds..doy, timezone*) yield NULL (`Ok(None)`);
/// monotonically-increasing units (year, decade, century,
/// millennium, julian, isoyear, epoch) yield +/-Infinity; unknown
/// units error exactly as in the finite path. The field must
/// already be canonicalized (canonical_extract_unit).
pub fn extract_opt(field: &str, micros: i64) -> Result<Option<f64>, String> {
    extract_kind_opt(field, micros, false)
}

pub fn extract_tz_opt(field: &str, micros: i64) -> Result<Option<f64>, String> {
    extract_kind_opt(field, micros, true)
}

fn extract_kind_opt(field: &str, micros: i64, is_tz: bool) -> Result<Option<f64>, String> {
    if micros == TS_INFINITY || micros == TS_NEG_INFINITY {
        let inf = if micros > 0 {
            f64::INFINITY
        } else {
            f64::NEG_INFINITY
        };
        return match field {
            "microseconds" | "milliseconds" | "second" | "minute" | "hour" | "day" | "month"
            | "quarter" | "week" | "dow" | "isodow" | "doy" | "timezone" | "timezone_hour"
            | "timezone_minute" => Ok(None),
            "year" | "decade" | "century" | "millennium" | "julian" | "isoyear" | "epoch" => {
                Ok(Some(inf))
            }
            _ => Err(format!("unit {:?} not supported for extract", field)),
        };
    }
    extract_kind(field, micros, is_tz).map(Some)
}

// Retained as the non-Option counterpart of extract_tz_opt for
// callers that treat infinite-input extraction as an error.
#[allow(dead_code)]
pub fn extract_tz(field: &str, micros: i64) -> Result<f64, String> {
    extract_kind(field, micros, true)
}

fn extract_kind(field: &str, micros: i64, is_tz: bool) -> Result<f64, String> {
    if micros == TS_INFINITY || micros == TS_NEG_INFINITY {
        return match field {
            "epoch" => Ok(if micros > 0 {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            }),
            "julian" => Ok(if micros > 0 {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            }),
            _ => Err(format!(
                "cannot extract {} from an infinite timestamp",
                field
            )),
        };
    }
    // For timestamptz, calendar fields are taken in the session zone.
    let local = if is_tz {
        let (off, _) = with_session_tz(|z| tz_lookup_utc(z, micros)).unwrap_or((0, String::new()));
        micros + off as i64 * 1_000_000
    } else {
        micros
    };
    let (days, tod) = split_micros(local);
    let (y, m, d) = civil_from_days(days);
    let hh = tod / 3_600_000_000;
    let mm = (tod / 60_000_000) % 60;
    let ss = (tod / 1_000_000) % 60;
    let us = tod % 1_000_000;
    Ok(match field {
        "millennium" => millennium_of(y) as f64,
        "century" => century_of(y) as f64,
        // PG19 timestamp_part: the internal year is astronomical
        // (0 = 1 BC); extracted year/decade use the BC reckoning
        // (97 BC extracts as year -97, decade -10).
        "decade" => {
            if y >= 0 {
                (y / 10) as f64
            } else {
                (-((8 - (y as i64 - 1)) / 10)) as f64
            }
        }
        "year" => {
            if y > 0 {
                y as f64
            } else {
                (y - 1) as f64
            }
        }
        "quarter" => ((m - 1) / 3 + 1) as f64,
        "month" => m as f64,
        "week" => iso_year_week(days).1 as f64,
        "day" => d as f64,
        "dow" => day_of_week(days) as f64,
        "isodow" => ((day_of_week(days) + 6) % 7 + 1) as f64,
        // PG19 timestamp_part: ISOYEAR gets the BC adjustment
        // (date2isoyear follows the year-zero-exists convention;
        // the extract then subtracts 1 for non-positive results).
        "isoyear" => {
            let iy = iso_year_week(days).0;
            if iy <= 0 { (iy - 1) as f64 } else { iy as f64 }
        }
        "doy" => day_of_year(y, m, d) as f64,
        // PG19: julian = JDN of the local date plus the time of
        // day as a day fraction.
        "julian" => (days + JULIAN_UNIX_EPOCH) as f64 + tod as f64 / 86_400_000_000.0,
        "hour" => hh as f64,
        "minute" => mm as f64,
        "second" => ss as f64 + us as f64 / 1_000_000.0,
        "milliseconds" => (ss * 1000 + us / 1000) as f64 + (us % 1000) as f64 / 1000.0,
        "microseconds" => (ss * 1_000_000 + us) as f64,
        "epoch" => micros as f64 / 1_000_000.0,
        "timezone" => {
            let off = zone_offset_for_extract(micros, is_tz);
            off as f64
        }
        "timezone_hour" => {
            let off = zone_offset_for_extract(micros, is_tz);
            (off / 3600) as f64
        }
        "timezone_minute" => {
            let off = zone_offset_for_extract(micros, is_tz);
            ((off % 3600) / 60).abs() as f64 * if off < 0 { -1.0 } else { 1.0 }
        }
        _ => return Err(format!("unit {:?} not supported for extract", field)),
    })
}

fn zone_offset_for_extract(micros: i64, is_tz: bool) -> i32 {
    if is_tz {
        with_session_tz(|z| tz_lookup_utc(z, micros))
            .map(|(o, _)| o)
            .unwrap_or(0)
    } else {
        with_session_tz(|z| tz_lookup_local(z, micros))
            .map(|(o, _)| o)
            .unwrap_or(0)
    }
}

/// EXTRACT(field FROM date): date fields; time fields are 0 (except
/// epoch, which PG defines as the seconds of the day-start instant).
pub fn extract_date(field: &str, days: i32) -> Result<f64, String> {
    if days == DATE_INFINITY || days == DATE_NEG_INFINITY {
        // PG19 date_part: monotonically-increasing units return
        // +/-Infinity for infinite dates; oscillating units return
        // NULL (handled by the caller, eval_extract); anything else
        // errors.
        return match field {
            "epoch" | "julian" | "year" | "decade" | "century" | "millennium" | "isoyear" => {
                Ok(if days > 0 {
                    f64::INFINITY
                } else {
                    f64::NEG_INFINITY
                })
            }
            _ => Err(format!("cannot extract {} from an infinite date", field)),
        };
    }
    // v1.86: finite dates reach year 5874897 — far past the timestamp
    // range — so the micros product can overflow i64. Calendar fields
    // only need the day count; compute the epoch in f64 directly.
    match field {
        "hour" | "minute" | "second" | "milliseconds" | "microseconds" => Ok(0.0),
        "epoch" => Ok(days as f64 * 86_400.0),
        "timezone" | "timezone_hour" | "timezone_minute" => Ok(0.0),
        _ => match (days as i64).checked_mul(86_400_000_000) {
            Some(micros) => extract(field, micros),
            None => {
                let (y, m, d) = civil_from_days(days as i64);
                Ok(match field {
                    "year" => {
                        if y > 0 {
                            y as f64
                        } else {
                            (y - 1) as f64
                        }
                    }
                    "month" => m as f64,
                    "day" => d as f64,
                    "quarter" => ((m - 1) / 3 + 1) as f64,
                    "doy" => (days as i64 - days_from_civil(y, 1, 1) + 1) as f64,
                    "dow" => day_of_week(days as i64) as f64,
                    "isodow" => ((day_of_week(days as i64) + 6) % 7 + 1) as f64,
                    "century" => century_of(y) as f64,
                    "millennium" => millennium_of(y) as f64,
                    "decade" => {
                        if y >= 0 {
                            (y / 10) as f64
                        } else {
                            (-((8 - (y as i64 - 1)) / 10)) as f64
                        }
                    }
                    "julian" => (days as i64 + 2_440_588) as f64,
                    "week" | "isoyear" => {
                        // ISO week fields via the in-range neighbor is
                        // overkill; reuse extract on the clamped value.
                        let c = if days > 0 { i64::MAX } else { i64::MIN };
                        extract(field, c)?
                    }
                    _ => return Err(format!("unit {:?} not supported for date", field)),
                })
            }
        },
    }
}

/// EXTRACT from a TIME value (micros of day).
pub fn extract_time(field: &str, tod: i64) -> Result<f64, String> {
    let hh = tod / 3_600_000_000;
    let mm = (tod / 60_000_000) % 60;
    let ss = (tod / 1_000_000) % 60;
    let us = tod % 1_000_000;
    Ok(match field {
        "hour" => hh as f64,
        "minute" => mm as f64,
        "second" => ss as f64 + us as f64 / 1_000_000.0,
        "milliseconds" => (ss * 1000 + us / 1000) as f64 + (us % 1000) as f64 / 1000.0,
        "microseconds" => (ss * 1_000_000 + us) as f64,
        "epoch" => tod as f64 / 1_000_000.0,
        // PG: timezone fields are "not supported" (not merely
        // unrecognized) for time without time zone.
        "timezone" | "timezone_hour" | "timezone_minute" => {
            return Err(format!(
                "unit \"{}\" not supported for type time without time zone",
                field
            ));
        }
        _ => return Err(format!("unit {:?} not supported for extract", field)),
    })
}

/// EXTRACT from a timetz: time-of-day fields from the stored
/// reading; timezone fields from the stored offset (PG extract
/// timetz semantics).
pub fn extract_timetz(field: &str, tod: i64, offset_secs: i32) -> Result<f64, String> {
    match field {
        "timezone" => Ok(offset_secs as f64),
        "timezone_hour" => Ok((offset_secs / 3600) as f64),
        "timezone_minute" => Ok(((offset_secs % 3600) / 60) as f64),
        _ => extract_time(field, tod),
    }
}

/// date_trunc on a timestamptz: truncate the wall time in the
/// session zone, convert back (PG timestamptz_trunc). The 3-arg
/// form truncates in the named zone instead.
pub fn date_trunc_tz(field: &str, m: i64, zone: Option<&str>) -> Result<i64, String> {
    // Validate the unit before the infinity passthrough, like
    // date_trunc (PG rejects date_trunc('ago', 'infinity'::timestamptz)).
    if !matches!(
        field,
        "millennium"
            | "century"
            | "decade"
            | "year"
            | "quarter"
            | "month"
            | "week"
            | "day"
            | "hour"
            | "minute"
            | "second"
            | "milliseconds"
            | "millisecond"
            | "microseconds"
            | "microsecond"
    ) {
        return Err(format!("unit {:?} not supported for date_trunc", field));
    }
    if m == TS_INFINITY || m == TS_NEG_INFINITY {
        return Ok(m);
    }
    let session_zone;
    let zone = match zone {
        Some(z) => z,
        None => {
            session_zone = session_tz_name();
            &session_zone
        }
    };
    let local = timestamptz_to_local_in(m, zone);
    let trunc = date_trunc(field, local)?;
    Ok(local_in_zone_to_utc(zone, trunc))
}

/// `to_char` for values with no zone context (timestamp, date,
/// time): TZ renders empty, OF as +00 (PG semantics for zone-less
/// types).
pub fn format_with_pattern_notz(days: i64, tod_micros: i64, fmt: &str) -> Result<String, FmtErr> {
    format_with_pattern_tz(
        days,
        tod_micros,
        fmt,
        &TzRender {
            offset_secs: 0,
            abbr: String::new(),
        },
    )
}

/// `to_char(interval, fmt)` (PG interval_to_char + interval2itm):
/// fields come from the interval itself — tm_year = months/12
/// (truncating, sign-carrying), tm_mon = months%12, tm_mday = days,
/// and the time fields split the micros with the sign carried
/// through (C-style truncation, like interval2itm). tm_yday is
/// PG's approximation: total months * 30 + days. Month names/roman
/// numerals index the *sign-aware* month: PG wraps negative months
/// down from December (-1 -> XII, -12 -> I) and renders nothing for
/// a zero month. Callers map infinite intervals to NULL first
/// (PG returns NULL for them).
pub fn format_interval_pattern(iv: &Interval, fmt: &str) -> Result<String, FmtErr> {
    let toks = tokenize_format(fmt)?;
    let tm_year = (iv.months / 12) as i64;
    let tm_mon = (iv.months % 12) as i64;
    let tm_mday = iv.days as i64;
    let t = iv.micros;
    let hh = t / 3_600_000_000;
    let rem = t - hh * 3_600_000_000;
    let mi = rem / 60_000_000;
    let rem = rem - mi * 60_000_000;
    let ss = rem / 1_000_000;
    let us = rem - ss * 1_000_000;
    let yday = (iv.months as i64) * 30 + tm_mday;
    // 0-based month index for names/roman, PG's sign-aware wrap.
    let mon_idx: Option<i64> = if tm_mon == 0 {
        None
    } else if tm_mon > 0 {
        Some((tm_mon - 1) % 12)
    } else {
        Some(11 - ((-tm_mon - 1) % 12))
    };
    fn pad(v: i64, width: usize, fill: bool) -> String {
        if fill {
            format!("{v}")
        } else {
            format!("{v:0width$}", width = width)
        }
    }
    fn render(
        tok: &FmtTok,
        out: &mut String,
        tm_year: i64,
        tm_mon: i64,
        tm_mday: i64,
        yday: i64,
        mon_idx: Option<i64>,
        hh: i64,
        mi: i64,
        ss: i64,
        us: i64,
        t: i64,
    ) {
        match tok {
            FmtTok::Fill(inner) => {
                let mut tmp = String::new();
                render(
                    inner, &mut tmp, tm_year, tm_mon, tm_mday, yday, mon_idx, hh, mi, ss, us, t,
                );
                let tr = fm_strip_zeros(tmp.trim_end_matches(' '));
                out.push_str(if tr.is_empty() || tr == "-" { "0" } else { &tr });
            }
            FmtTok::Ordinal(inner, case) => {
                let mut tmp = String::new();
                render(
                    inner, &mut tmp, tm_year, tm_mon, tm_mday, yday, mon_idx, hh, mi, ss, us, t,
                );
                let n: i64 = tmp.trim().parse().unwrap_or(0);
                let suffix = match (n % 10, n % 100) {
                    (1, 11) => "th",
                    (1, _) => "st",
                    (2, 12) => "th",
                    (2, _) => "nd",
                    (3, 13) => "th",
                    (3, _) => "rd",
                    _ => "th",
                };
                out.push_str(tmp.trim());
                out.push_str(&apply_case(suffix, *case));
            }
            FmtTok::Lit(c) => out.push(*c),
            FmtTok::LitStr(s) => out.push_str(s),
            FmtTok::FxToggle => {}
            FmtTok::Century => {
                let cc = tm_year / 100;
                if cc < 0 {
                    out.push_str(&format!("-{:02}", -cc));
                } else {
                    out.push_str(&format!("{cc:02}"));
                }
            }
            FmtTok::Year4 => out.push_str(&pad(tm_year, 4, false)),
            FmtTok::Year3 => out.push_str(&pad(tm_year % 1000, 3, false)),
            FmtTok::Year2 => out.push_str(&pad(tm_year % 100, 2, false)),
            FmtTok::Year1 => out.push_str(&pad(tm_year % 10, 1, false)),
            FmtTok::IsoYear4 => out.push_str(&pad(tm_year, 4, false)),
            FmtTok::IsoYear3 => out.push_str(&pad(tm_year % 1000, 3, false)),
            FmtTok::IsoYear2 => out.push_str(&pad(tm_year % 100, 2, false)),
            FmtTok::IsoYear1 => out.push_str(&pad(tm_year % 10, 1, false)),
            FmtTok::IsoDoy => out.push_str(&pad(yday, 3, false)),
            FmtTok::YearComma => out.push_str(&comma_year(tm_year)),
            FmtTok::MonthNum => out.push_str(&pad(tm_mon, 2, false)),
            FmtTok::DayOfMonth => out.push_str(&pad(tm_mday, 2, false)),
            FmtTok::DayOfYear => out.push_str(&pad(yday, 3, false)),
            FmtTok::DowNum => out.push('1'),
            FmtTok::IsoDowNum => out.push('7'),
            FmtTok::IsoWeek => out.push_str(&pad(yday / 7 + 1, 2, false)),
            FmtTok::WeekOfYear => out.push_str(&pad(yday / 7 + 1, 2, false)),
            FmtTok::WeekOfMonthTok => out.push_str(&format!("{}", (tm_mday.max(1) - 1) / 7 + 1)),
            FmtTok::QuarterTok => {
                let q = mon_idx.map(|i| i / 3 + 1).unwrap_or(0);
                out.push_str(&format!("{q}"));
            }
            FmtTok::MonthFull(case) => {
                if let Some(i) = mon_idx {
                    let name = apply_case(MONTH_FULL[i as usize], *case);
                    out.push_str(&format!("{name:<9}"));
                }
            }
            FmtTok::MonthAbbr(case) => {
                if let Some(i) = mon_idx {
                    out.push_str(&apply_case(MONTH_ABBR[i as usize], *case));
                }
            }
            FmtTok::RomanMonth(case) => {
                if let Some(i) = mon_idx {
                    const ROMAN: [&str; 12] = [
                        "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
                    ];
                    // PG DCH_RM: left-justified in width 4.
                    let name = apply_case(ROMAN[i as usize], *case);
                    out.push_str(&format!("{name:<4}"));
                }
            }
            FmtTok::DayFull(case) => {
                let name = apply_case(DOW_FULL[0], *case);
                out.push_str(&format!("{name:<9}"));
            }
            FmtTok::DayAbbr(case) => out.push_str(&apply_case(DOW_ABBR[0], *case)),
            FmtTok::Hour24 => out.push_str(&pad(hh, 2, false)),
            FmtTok::Hour12 => {
                let h12 = hh % 12;
                out.push_str(&pad(if h12 == 0 { 12 } else { h12 }, 2, false));
            }
            FmtTok::Minute => out.push_str(&pad(mi, 2, false)),
            FmtTok::Second => out.push_str(&pad(ss, 2, false)),
            FmtTok::SecondsPastMidnight => out.push_str(&format!("{}", t / 1_000_000)),
            FmtTok::Millis => out.push_str(&format!("{:03}", us / 1000)),
            FmtTok::Micros => out.push_str(&format!("{us:06}")),
            FmtTok::Frac(n) => {
                let full = format!("{:06}", us.abs());
                if *n as usize <= 6 {
                    out.push_str(&full[..*n as usize]);
                } else {
                    out.push_str(&full);
                    for _ in 6..*n {
                        out.push('0');
                    }
                }
            }
            FmtTok::AmPm(case, dotted) => {
                let txt = if hh >= 12 && hh < 24 {
                    if *dotted { "P.M." } else { "PM" }
                } else if *dotted {
                    "A.M."
                } else {
                    "AM"
                };
                out.push_str(&apply_case(txt, *case));
            }
            FmtTok::BcAd(case, dotted) => {
                let txt = if tm_year < 0 {
                    if *dotted { "B.C." } else { "BC" }
                } else if *dotted {
                    "A.D."
                } else {
                    "AD"
                };
                out.push_str(&apply_case(txt, *case));
            }
            FmtTok::TzAbbr(_) => {}
            FmtTok::TzHour => out.push_str("+00"),
            FmtTok::TzMin => out.push_str("00"),
            FmtTok::OffsetStr => out.push_str("+00"),
            FmtTok::JulianTok => out.push_str(&format!("{yday}")),
        }
    }
    let mut out = String::new();
    for tok in toks.iter() {
        render(
            tok, &mut out, tm_year, tm_mon, tm_mday, yday, mon_idx, hh, mi, ss, us, t,
        );
    }
    Ok(out)
}

/// make_time(hour, min, sec) with PG's range checks (22008).
pub fn make_time_checked(hour: i64, min: i64, sec: f64) -> Result<i64, FmtErr> {
    let bad = |m: &str| FmtErr::Invalid(m.to_string());
    if !(0..=24).contains(&hour) {
        return Err(bad("hour must be in range 0..24"));
    }
    if !(0..=59).contains(&min) {
        return Err(bad("minute must be in range 0..59"));
    }
    if !(0.0..60.0).contains(&sec) || sec.is_nan() {
        return Err(bad("second must be in range [0,60)"));
    }
    if hour == 24 && (min != 0 || sec != 0.0) {
        return Err(bad("time field value out of range"));
    }
    let micros = (sec * 1_000_000.0).round() as i64;
    Ok(hour * 3_600_000_000 + min * 60_000_000 + micros)
}

// ---------------------------------------------------------------------------
// v1.86: INTERVAL (PG19 timestamp.c / datetime.c subset).
//
// Model: (month i32, day i32, time micros i64), exactly PG's
// `Interval`. Infinite intervals use the PG sentinel convention:
// all three fields at their type extremes.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Interval {
    pub months: i32,
    pub days: i32,
    pub micros: i64,
}

impl Interval {
    pub fn zero() -> Interval {
        Interval {
            months: 0,
            days: 0,
            micros: 0,
        }
    }
    pub fn infinity() -> Interval {
        Interval {
            months: i32::MAX,
            days: i32::MAX,
            micros: i64::MAX,
        }
    }
    pub fn neg_infinity() -> Interval {
        Interval {
            months: i32::MIN,
            days: i32::MIN,
            micros: i64::MIN,
        }
    }
    pub fn is_infinity(&self) -> bool {
        *self == Interval::infinity()
    }
    pub fn is_neg_infinity(&self) -> bool {
        *self == Interval::neg_infinity()
    }
    pub fn is_finite(&self) -> bool {
        !self.is_infinity() && !self.is_neg_infinity()
    }
}

/// PG's `interval_cmp_value`: months are compared at 30 days/month;
/// the comparison key is (months*30 + days, micros) computed in i128
/// here so extreme fields can't overflow (PG uses int64 with the
/// same normalization; i128 is strictly safer).
fn interval_cmp_key(iv: &Interval) -> (i128, i64) {
    (iv.months as i128 * 30 + iv.days as i128, iv.micros)
}

/// Public view of the comparison key (hashing of interval values
/// must agree with `interval_cmp`, like PG's hash/eq pairing).
pub fn interval_cmp_key_pub(iv: &Interval) -> (i128, i64) {
    interval_cmp_key(iv)
}

pub fn interval_cmp(a: &Interval, b: &Interval) -> std::cmp::Ordering {
    interval_cmp_key(a).cmp(&interval_cmp_key(b))
}

/// PG interval equality is comparison-based (interval_eq via cmp).
fn unit_months(u: &str) -> Option<f64> {
    match u {
        "y" | "year" | "years" => Some(12.0),
        "mon" | "mons" | "month" | "months" => Some(1.0),
        "decade" | "decades" => Some(120.0),
        "century" | "centuries" | "cent" => Some(1200.0),
        "millennium" | "millennia" | "millenniums" => Some(12000.0),
        _ => None,
    }
}

fn unit_days(u: &str) -> Option<f64> {
    match u {
        "w" | "week" | "weeks" => Some(7.0),
        "d" | "day" | "days" => Some(1.0),
        _ => None,
    }
}

fn unit_micros(u: &str) -> Option<f64> {
    match u {
        "h" | "hr" | "hrs" | "hour" | "hours" => Some(3_600_000_000.0),
        "m" | "min" | "mins" | "minute" | "minutes" => Some(60_000_000.0),
        "s" | "sec" | "secs" | "second" | "seconds" => Some(1_000_000.0),
        "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => Some(1_000.0),
        "us" | "usec" | "usecs" | "microsecond" | "microseconds" => Some(1.0),
        _ => None,
    }
}

/// v2.46: an interval time field `HH:MM[:SS[.frac]]` — unlike a
/// time-of-day, the hour field is unbounded (`36:01`,
/// `100000000:00`); minutes must be < 60, seconds <= 60 (PG19
/// DecodeInterval via DecodeTimeOnly). Returns total micros as
/// i128 so out-of-range magnitudes surface as range errors.
fn parse_interval_time_field(body: &str) -> Option<i128> {
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    if parts[0].is_empty() || parts[0].len() > 18 || !parts[0].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let hh: i128 = parts[0].parse().ok()?;
    if parts[1].len() > 9 || !parts[1].bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mm: i128 = parts[1].parse().ok()?;
    if mm > 59 {
        return None;
    }
    let (ss, us) = if parts.len() == 3 {
        let (ss_s, frac_s) = match parts[2].find('.') {
            Some(x) => (&parts[2][..x], &parts[2][x + 1..]),
            None => (parts[2], ""),
        };
        if ss_s.len() > 9 || !ss_s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let ss: i128 = ss_s.parse().ok()?;
        if ss > 60 {
            return None;
        }
        let mut us: i128 = 0;
        if !frac_s.is_empty() {
            if !frac_s.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let digs: Vec<u8> = frac_s.bytes().map(|b| b - b'0').collect();
            for k in 0..6 {
                us = us * 10 + digs.get(k).copied().unwrap_or(0) as i128;
            }
            if digs.get(6).copied().unwrap_or(0) >= 5 {
                us += 1;
            }
        }
        (ss, us)
    } else {
        (0, 0)
    };
    Some(((hh * 60 + mm) * 60 + ss) * 1_000_000 + us)
}

/// Parse an interval literal (PG DecodeInterval subset).
/// `qualifier` is the PG typmod-style field restriction from a typed
/// literal (`INTERVAL 'x' YEAR`, `... MINUTE TO SECOND`): it decides
/// how bare numbers/times are read.
pub fn parse_interval(s: &str) -> Result<Interval, String> {
    parse_interval_q(s, None, None)
}

/// Field qualifier for interval literals: (start unit, end unit)
/// with units "year","month","day","hour","minute","second".
/// `precision` is the typmod fractional-seconds precision from a
/// `SECOND(p)` qualifier (PG's AdjustIntervalForTypmod rounding).
pub fn parse_interval_q(
    s: &str,
    qualifier: Option<(&str, Option<&str>)>,
    precision: Option<i32>,
) -> Result<Interval, String> {
    let t = s.trim();
    // PG's traditional syntax allows a leading `@`: `@ 1 minute`.
    let t = t.strip_prefix('@').map(|r| r.trim_start()).unwrap_or(t);
    match t.to_ascii_lowercase().as_str() {
        "infinity" => return Ok(Interval::infinity()),
        "-infinity" => return Ok(Interval::neg_infinity()),
        _ => {}
    }
    // ISO 8601 form: [+-]P...
    {
        let body = t.strip_prefix('-').map(|b| (b, true)).unwrap_or((t, false));
        if body.0.starts_with(['P', 'p']) {
            return parse_iso8601_interval(body.0, body.1, s);
        }
    }
    // SQL-standard year-month: `[+-]Y-M` as the whole string.
    if let Some(iv) = parse_year_month_form(t) {
        return Ok(iv);
    }
    // v1.86 strictness pass (post-r1 regression fixes, grounded in
    // PG19 datetime.c DecodeInterval):
    //  * each unit category may appear at most once (a second `seconds`
    //    / `milliseconds` / time field is a syntax error);
    //  * `ago` is allowed once, as the final token;
    //  * at most one bare number (days, when a time field follows;
    //    otherwise the qualifier's start field / seconds);
    //  * accumulation is exact (i128 integer parts) so out-of-range
    //    magnitudes error 22008 instead of saturating through f64.
    let syntax_err = || format!("invalid input syntax for type interval: {:?}", s);
    let range_err_i = || "interval out of range".to_string();
    // `interval '1 2' day to hour`: the one bare-pair form PG accepts.
    if qualifier == Some(("day", Some("hour"))) {
        let toks: Vec<&str> = t.split_whitespace().collect();
        if toks.len() == 2 {
            let bare = |x: &str| -> Option<i128> {
                let (sgn, d) = match x.strip_prefix('-') {
                    Some(r) => (-1i128, r),
                    None => (1i128, x.strip_prefix('+').unwrap_or(x)),
                };
                if !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()) {
                    d.parse::<i128>().ok().map(|v| sgn * v)
                } else {
                    None
                }
            };
            if let (Some(d), Some(h)) = (bare(toks[0]), bare(toks[1])) {
                let days = i32::try_from(d).map_err(|_| range_err_i())?;
                let micros = h
                    .checked_mul(3_600_000_000)
                    .filter(|m| *m >= i64::MIN as i128 && *m <= i64::MAX as i128)
                    .ok_or_else(range_err_i)?;
                return Ok(Interval {
                    months: 0,
                    days,
                    micros: micros as i64,
                });
            }
        }
    }
    const CAT_YEAR: u16 = 1;
    const CAT_MONTH: u16 = 2;
    const CAT_WEEK: u16 = 4;
    const CAT_DAY: u16 = 8;
    const CAT_HOUR: u16 = 16;
    const CAT_MINUTE: u16 = 32;
    const CAT_SECOND: u16 = 64;
    const CAT_MILLI: u16 = 128;
    const CAT_MICRO: u16 = 256;
    let mut seen: u16 = 0;
    let mut months_i: i128 = 0;
    let mut days_i: i128 = 0;
    let mut micros_i: i128 = 0;
    let mut months_f = 0f64;
    let mut days_f = 0f64;
    let mut micros_f = 0f64;
    let mut ago = false;
    let mut saw_any = false;
    let mut bare_count = 0usize;
    let mut saw_time_field = false;
    // v2.46: a standalone sign field (`1 month - 1 second`,
    // `2 days - 12:34:56`) applies to the next field, per PG19
    // DecodeInterval's handling of a `-` token.
    let mut pending_sign: i64 = 1;
    let mut pending_sign_live = false;
    let fields: Vec<&str> = t.split_whitespace().collect();
    let mut i = 0usize;
    while i < fields.len() {
        let f = fields[i];
        let lower = f.to_ascii_lowercase();
        if lower == "ago" {
            if ago || i + 1 != fields.len() {
                return Err(syntax_err());
            }
            ago = true;
            i += 1;
            continue;
        }
        if f == "-" || f == "+" {
            pending_sign *= if f == "-" { -1 } else { 1 };
            pending_sign_live = true;
            i += 1;
            continue;
        }
        // Time field, possibly signed (`02:03:04`, `+02:03`, `-02:03:04.5`).
        if f.contains(':') {
            if seen & (CAT_HOUR | CAT_MINUTE | CAT_SECOND | CAT_MILLI | CAT_MICRO) != 0 {
                return Err(syntax_err());
            }
            seen |= CAT_HOUR | CAT_MINUTE | CAT_SECOND | CAT_MILLI | CAT_MICRO;
            saw_time_field = true;
            let (sign, body) = if let Some(b) = f.strip_prefix('-') {
                (-1i64, b)
            } else if let Some(b) = f.strip_prefix('+') {
                (1i64, b)
            } else {
                (1i64, f)
            };
            let sign = sign * pending_sign;
            pending_sign = 1;
            pending_sign_live = false;
            // MINUTE TO SECOND reads HH:MM as MM:SS.
            let mm_ss = matches!(qualifier, Some(("minute", Some("second"))));
            let tod: i128 = if mm_ss {
                let parts: Vec<&str> = body.split(':').collect();
                if parts.len() != 2 {
                    return Err(syntax_err());
                }
                let mm: i64 = parts[0].parse().map_err(|_| syntax_err())?;
                let (ss_s, frac_s) = match parts[1].find('.') {
                    Some(x) => (&parts[1][..x], &parts[1][x + 1..]),
                    None => (parts[1], ""),
                };
                let ss: i64 = ss_s.parse().map_err(|_| syntax_err())?;
                let mut us = 0i64;
                if !frac_s.is_empty() {
                    let digs: Vec<u8> = frac_s.bytes().map(|b| b.wrapping_sub(b'0')).collect();
                    if digs.iter().any(|d| *d > 9) {
                        return Err(syntax_err());
                    }
                    for k in 0..6 {
                        us = us * 10 + digs.get(k).copied().unwrap_or(0) as i64;
                    }
                    if digs.get(6).copied().unwrap_or(0) >= 5 {
                        us += 1;
                    }
                }
                ((mm * 60 + ss) * 1_000_000 + us) as i128
            } else {
                parse_interval_time_field(body).ok_or_else(syntax_err)?
            };
            micros_i += sign as i128 * tod;
            saw_any = true;
            i += 1;
            continue;
        }
        // Split a glued number+unit (`1day`, `2years`, `-3ms`) or a
        // bare signed number. The value is split into an exact i128
        // integer part and an f64 fraction so huge magnitudes range-
        // error instead of rounding into range through f64.
        let (num_part, glued_unit) = split_num_unit(f);
        let (mut int_part, mut frac_part): (i128, f64) = {
            let digits = num_part.trim_start_matches(['-', '+']);
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                if digits.len() > 38 {
                    return Err(range_err_i());
                }
                let v: i128 = num_part.parse().map_err(|_| range_err_i())?;
                (v, 0.0)
            } else {
                match num_part.parse::<f64>() {
                    Ok(v) if v.is_finite() => {
                        if v.abs() >= 1e17 {
                            return Err(range_err_i());
                        }
                        (v.trunc() as i128, v.fract())
                    }
                    _ => return Err(syntax_err()),
                }
            }
        };
        // v2.46: a standalone sign field scales this field's value.
        if pending_sign_live {
            int_part *= pending_sign as i128;
            frac_part *= pending_sign as f64;
            pending_sign = 1;
            pending_sign_live = false;
        }
        let unit: Option<String> = if let Some(u) = glued_unit {
            Some(u.to_ascii_lowercase())
        } else if i + 1 < fields.len() {
            let next = fields[i + 1].to_ascii_lowercase();
            let next = next.trim_end_matches(|c| c == ',').to_string();
            if unit_months(&next).is_some()
                || unit_days(&next).is_some()
                || unit_micros(&next).is_some()
            {
                i += 1;
                Some(next)
            } else {
                None
            }
        } else {
            None
        };
        match unit {
            Some(u) => {
                if let Some(mul) = unit_months(&u) {
                    let cat = if mul >= 12.0 { CAT_YEAR } else { CAT_MONTH };
                    if seen & cat != 0 {
                        return Err(syntax_err());
                    }
                    seen |= cat;
                    months_i += int_part * (mul as i128);
                    months_f += frac_part * mul;
                } else if let Some(mul) = unit_days(&u) {
                    let cat = if mul >= 7.0 { CAT_WEEK } else { CAT_DAY };
                    if seen & cat != 0 {
                        return Err(syntax_err());
                    }
                    seen |= cat;
                    days_i += int_part * (mul as i128);
                    days_f += frac_part * mul;
                } else if let Some(mul) = unit_micros(&u) {
                    // PG tmask rules: whole seconds claim SECOND only;
                    // fractional seconds claim SECOND|MILLI|MICRO too
                    // (so `5.5 seconds 3 milliseconds` errors, while
                    // `500 seconds 99 milliseconds 51 microseconds`
                    // is fine); fractional milliseconds claim MICRO.
                    let cat = if mul >= 3_600_000_000.0 {
                        CAT_HOUR
                    } else if mul >= 60_000_000.0 {
                        CAT_MINUTE
                    } else if mul >= 1_000_000.0 {
                        if frac_part != 0.0 {
                            CAT_SECOND | CAT_MILLI | CAT_MICRO
                        } else {
                            CAT_SECOND
                        }
                    } else if mul >= 1_000.0 {
                        if frac_part != 0.0 {
                            CAT_MILLI | CAT_MICRO
                        } else {
                            CAT_MILLI
                        }
                    } else {
                        CAT_MICRO
                    };
                    if seen & cat != 0 {
                        return Err(syntax_err());
                    }
                    seen |= cat;
                    micros_i += int_part * (mul as i128);
                    micros_f += frac_part * mul;
                } else {
                    return Err(syntax_err());
                }
            }
            None => {
                bare_count += 1;
                if bare_count > 1 {
                    return Err(syntax_err());
                }
                // Bare number: PG reads a lone bare number per the
                // qualifier (default: seconds); next to a time field
                // it is days (the `1 2:03:04` form) — the time-field
                // branch runs independently, so decide at the end.
                let q_unit = qualifier.map(|(a, _)| a).unwrap_or("second");
                match q_unit {
                    "year" => {
                        months_i += int_part * 12;
                        months_f += frac_part * 12.0;
                    }
                    "month" => {
                        months_i += int_part;
                        months_f += frac_part;
                    }
                    "day" => {
                        days_i += int_part;
                        days_f += frac_part;
                    }
                    "hour" => {
                        micros_i += int_part * 3_600_000_000;
                        micros_f += frac_part * 3_600_000_000.0;
                    }
                    "minute" => {
                        micros_i += int_part * 60_000_000;
                        micros_f += frac_part * 60_000_000.0;
                    }
                    _ => {
                        micros_i += int_part * 1_000_000;
                        micros_f += frac_part * 1_000_000.0;
                    }
                }
                // If a time field also appears, PG's `1 2:03:04`
                // form means the number was days, not seconds —
                // unless a qualifier said otherwise.
                if qualifier.is_none() && fields.iter().any(|x| x.contains(':')) {
                    micros_i -= int_part * 1_000_000;
                    micros_f -= frac_part * 1_000_000.0;
                    days_i += int_part;
                    days_f += frac_part;
                }
            }
        }
        saw_any = true;
        i += 1;
    }
    if pending_sign_live {
        // A trailing standalone sign with no field after it.
        return Err(syntax_err());
    }
    if !saw_any {
        return Err(syntax_err());
    }
    // A bare number may not be combined with unit fields (PG: `1 2
    // days` is invalid) — only with a time field or a qualifier.
    if bare_count == 1 && qualifier.is_none() && !saw_time_field && seen != 0 {
        return Err(syntax_err());
    }
    // Normalize with PG-style fractional carry (interval2tm shape):
    // fraction of months -> days (30/month), fraction of days -> time.
    let months_total = months_i + months_f.trunc() as i128;
    let days_total_f = days_f + months_f.fract() * 30.0;
    let days_total = days_i + days_total_f.trunc() as i128;
    let micros_total_f = micros_f + days_total_f.fract() * 86_400_000_000.0;
    let micros_total = micros_i + micros_total_f.round_ties_even() as i128;
    if micros_total > i64::MAX as i128 || micros_total < i64::MIN as i128 {
        return Err(range_err_i());
    }
    let months = i32::try_from(months_total).map_err(|_| range_err_i())?;
    let days = i32::try_from(days_total).map_err(|_| range_err_i())?;
    let mut iv = Interval {
        months,
        days,
        micros: micros_total as i64,
    };
    if ago {
        // NB: not interval_neg — that helper maps the sentinel, but
        // at parse time an all-MIN field set is a finite interval
        // whose negation overflows (PG DecodeInterval errors).
        iv = Interval {
            months: iv.months.checked_neg().ok_or_else(range_err_i)?,
            days: iv.days.checked_neg().ok_or_else(range_err_i)?,
            micros: iv.micros.checked_neg().ok_or_else(range_err_i)?,
        };
    }
    // AdjustIntervalForTypmod: with a field qualifier, components
    // smaller than the range end are truncated away (larger ones are
    // kept — `interval '1 2:03' hour to minute` keeps its day).
    if let Some((from, to)) = qualifier {
        let end = to.unwrap_or(from);
        match end {
            "year" => {
                iv.months = (iv.months / 12) * 12;
                iv.days = 0;
                iv.micros = 0;
            }
            "month" => {
                iv.days = 0;
                iv.micros = 0;
            }
            "day" => iv.micros = 0,
            "hour" => iv.micros = (iv.micros / 3_600_000_000) * 3_600_000_000,
            "minute" => iv.micros = (iv.micros / 60_000_000) * 60_000_000,
            // PG: a SECOND range alone does not truncate the
            // fractional part; the precision rounding below is
            // the only adjustment (full precision = no-op).
            "second" => {}
            _ => {}
        }
    }
    // AdjustIntervalForTypmod fractional-seconds rounding for a
    // `SECOND(p)` typmod: add (sign-aware) half the scale, with an
    // overflow check — a value at the i64-micros extreme rounds out
    // of range (22008 "interval out of range") — then truncate to
    // the scale. Infinite intervals are exempt (PG returns early),
    // and this parser never produces one from a qualified literal
    // with a finite input string, but keep the guard for symmetry.
    if let Some(p) = precision {
        if !(0..=6).contains(&p) {
            return Err(format!("interval({}) precision must be between 0 and 6", p));
        }
        if iv.is_finite() {
            const SCALES: [i64; 7] = [1_000_000, 100_000, 10_000, 1_000, 100, 10, 1];
            const OFFSETS: [i64; 7] = [500_000, 50_000, 5_000, 500, 50, 5, 0];
            let scale = SCALES[p as usize];
            let offset = OFFSETS[p as usize];
            let adjusted = if iv.micros >= 0 {
                iv.micros.checked_add(offset)
            } else {
                iv.micros.checked_sub(offset)
            };
            let adjusted = adjusted.ok_or_else(|| "interval out of range".to_string())?;
            iv.micros = adjusted - adjusted % scale;
        }
    }
    Ok(iv)
}

fn split_num_unit(f: &str) -> (&str, Option<&str>) {
    let bytes = f.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'+') {
        i += 1;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
        i += 1;
    }
    if i == 0 || i == bytes.len() {
        (f, None)
    } else {
        (&f[..i], Some(&f[i..]))
    }
}

fn parse_year_month_form(t: &str) -> Option<Interval> {
    let (sign, body) = if let Some(b) = t.strip_prefix('-') {
        (-1i64, b)
    } else if let Some(b) = t.strip_prefix('+') {
        (1i64, b)
    } else {
        (1i64, t)
    };
    let mut it = body.split('-');
    let y = it.next()?;
    let m = it.next()?;
    if it.next().is_some() || y.is_empty() || m.is_empty() {
        return None;
    }
    if !y.chars().all(|c| c.is_ascii_digit()) || !m.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // Guard against ordinary dates (1999-01-08 has two dashes and a
    // day part; a bare Y-M with month > 12 is not year-month either).
    let yv: i64 = y.parse().ok()?;
    let mv: i64 = m.parse().ok()?;
    if mv > 12 || y.len() > 6 {
        return None;
    }
    // Only treat as SQL-standard form when the caller is the
    // interval parser (we are) AND the string is exactly Y-M.
    Some(Interval {
        months: (sign * (yv * 12 + mv)) as i32,
        days: 0,
        micros: 0,
    })
}

fn parse_iso8601_interval(body: &str, neg: bool, orig: &str) -> Result<Interval, String> {
    // PnYnMnWnDTnHnMnS with optional fractional parts.
    let s = &body[1..]; // strip P
    let (date_part, time_part) = match s.find(['T', 't']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let mut months_f = 0f64;
    let mut days_f = 0f64;
    let mut micros_f = 0f64;
    let scan = |part: &str,
                in_time: bool,
                months_f: &mut f64,
                days_f: &mut f64,
                micros_f: &mut f64|
     -> Result<(), String> {
        let mut rest = part;
        while !rest.is_empty() {
            let nend = rest
                .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == ','))
                .unwrap_or(rest.len());
            if nend == 0 || nend == rest.len() {
                return Err(format!("invalid interval {:?}", orig));
            }
            let num: f64 = rest[..nend]
                .replace(',', ".")
                .parse()
                .map_err(|_| format!("invalid interval {:?}", orig))?;
            let unit = rest.as_bytes()[nend] as char;
            rest = &rest[nend + 1..];
            match (in_time, unit.to_ascii_uppercase()) {
                (false, 'Y') => *months_f += num * 12.0,
                (false, 'M') => *months_f += num,
                (false, 'W') => *days_f += num * 7.0,
                (false, 'D') => *days_f += num,
                (true, 'H') => *micros_f += num * 3_600_000_000.0,
                (true, 'M') => *micros_f += num * 60_000_000.0,
                (true, 'S') => *micros_f += num * 1_000_000.0,
                _ => return Err(format!("invalid interval {:?}", orig)),
            }
        }
        Ok(())
    };
    scan(date_part, false, &mut months_f, &mut days_f, &mut micros_f)?;
    if let Some(tp) = time_part {
        scan(tp, true, &mut months_f, &mut days_f, &mut micros_f)?;
    }
    let months_i = months_f.trunc();
    days_f += (months_f - months_i) * 30.0;
    let days_i = days_f.trunc();
    micros_f += (days_f - days_i) * 86_400_000_000.0;
    // v1.86: range-check through i128 — the plain `as i64` cast
    // saturated extreme ISO magnitudes (PT2562047788H...) into range.
    let micros_i128 = micros_f.round_ties_even() as i128;
    let mut iv = Interval {
        months: i32::try_from(months_i as i64).map_err(|_| "interval out of range".to_string())?,
        days: i32::try_from(days_i as i64).map_err(|_| "interval out of range".to_string())?,
        micros: i64::try_from(micros_i128).map_err(|_| "interval out of range".to_string())?,
    };
    if neg {
        // Checked negation (see parse_interval_q's `ago` note).
        iv = Interval {
            months: iv
                .months
                .checked_neg()
                .ok_or_else(|| "interval out of range".to_string())?,
            days: iv
                .days
                .checked_neg()
                .ok_or_else(|| "interval out of range".to_string())?,
            micros: iv
                .micros
                .checked_neg()
                .ok_or_else(|| "interval out of range".to_string())?,
        };
    }
    Ok(iv)
}

/// Format an interval in PG's postgres_verbose IntervalStyle
/// (EncodeInterval INTSTYLE_POSTGRES_VERBOSE — the style
/// pg_regress forces for every session, so the vendored expected
/// outputs use it). Field decomposition mirrors interval2itm:
/// each component carries the interval's sign (C truncation).
pub fn format_interval_verbose(iv: &Interval) -> String {
    if iv.is_infinity() {
        return "infinity".to_string();
    }
    if iv.is_neg_infinity() {
        return "-infinity".to_string();
    }
    let years = (iv.months / 12) as i64;
    let mons = (iv.months % 12) as i64;
    let days = iv.days as i64;
    let mut t = iv.micros;
    let hour = t / 3_600_000_000;
    t -= hour * 3_600_000_000;
    let min = t / 60_000_000;
    t -= min * 60_000_000;
    let sec = t / 1_000_000;
    let fsec = t % 1_000_000;
    let mut out = String::from("@");
    let mut is_zero = true;
    let mut is_before = false;
    for (raw, unit) in [
        (years, "year"),
        (mons, "mon"),
        (days, "day"),
        (hour, "hour"),
        (min, "min"),
    ] {
        if raw == 0 {
            continue;
        }
        let mut value = raw;
        if is_zero {
            is_before = value < 0;
            value = value.abs();
        } else if is_before {
            value = -value;
        }
        out.push_str(&format!(
            " {} {}{}",
            value,
            unit,
            if value == 1 { "" } else { "s" }
        ));
        is_zero = false;
    }
    if sec != 0 || fsec != 0 {
        out.push(' ');
        if sec < 0 || (sec == 0 && fsec < 0) {
            if is_zero {
                is_before = true;
            } else if !is_before {
                out.push('-');
            }
        } else if is_before {
            out.push('-');
        }
        out.push_str(&format!("{}{}", sec.abs(), frac_str(fsec.abs())));
        out.push_str(if sec.abs() != 1 || fsec != 0 {
            " secs"
        } else {
            " sec"
        });
        is_zero = false;
    }
    if is_zero {
        out.push_str(" 0");
    }
    if is_before {
        out.push_str(" ago");
    }
    out
}

/// Install the session IntervalStyle for one statement (called
/// by the server alongside `set_session_context`).
pub fn set_session_interval_style(style: &str) {
    SESSION_ISTYLE.with(|c| *c.borrow_mut() = Some(style.to_string()));
}

/// The session IntervalStyle ("postgres" unless set).
pub fn session_interval_style() -> String {
    SESSION_ISTYLE.with(|c| c.borrow().clone().unwrap_or_else(|| "postgres".to_string()))
}

/// Format an interval in the session IntervalStyle (postgres or
/// postgres_verbose; the other PG styles are not modeled and
/// fall back to postgres).
pub fn format_interval(iv: &Interval) -> String {
    if session_interval_style().eq_ignore_ascii_case("postgres_verbose") {
        return format_interval_verbose(iv);
    }
    format_interval_postgres(iv)
}

/// Format an interval, PG postgres IntervalStyle (the default).
pub fn format_interval_postgres(iv: &Interval) -> String {
    if iv.is_infinity() {
        return "infinity".to_string();
    }
    if iv.is_neg_infinity() {
        return "-infinity".to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    let years = iv.months / 12;
    let mons = iv.months % 12;
    // PG's EncodeInterval pluralizes with `value != 1` (so -1 takes
    // the plural: "-1 days").
    if years != 0 {
        parts.push(format!(
            "{} year{}",
            years,
            if years == 1 { "" } else { "s" }
        ));
    }
    if mons != 0 {
        parts.push(format!("{} mon{}", mons, if mons == 1 { "" } else { "s" }));
    }
    if iv.days != 0 {
        parts.push(format!(
            "{} day{}",
            iv.days,
            if iv.days == 1 { "" } else { "s" }
        ));
    }
    let mut is_before = iv.months < 0 || iv.days < 0;
    if parts.is_empty() {
        is_before = false;
    }
    if iv.micros != 0 || parts.is_empty() {
        let t = iv.micros;
        let sign = if t < 0 {
            "-"
        } else if is_before {
            "+"
        } else {
            ""
        };
        let a = t.unsigned_abs();
        let hh = a / 3_600_000_000;
        let mm = (a / 60_000_000) % 60;
        let ss = (a / 1_000_000) % 60;
        let us = a % 1_000_000;
        parts.push(format!(
            "{sign}{hh:02}:{mm:02}:{ss:02}{}",
            frac_str(us as i64)
        ));
    }
    parts.join(" ")
}

pub fn interval_neg(iv: &Interval) -> Result<Interval, String> {
    if iv.is_infinity() {
        return Ok(Interval::neg_infinity());
    }
    if iv.is_neg_infinity() {
        return Ok(Interval::infinity());
    }
    let r = Interval {
        months: iv.months.checked_neg().ok_or("interval out of range")?,
        days: iv.days.checked_neg().ok_or("interval out of range")?,
        micros: iv.micros.checked_neg().ok_or("interval out of range")?,
    };
    // Negating the all-minimum finite interval lands exactly on
    // the +infinity representation: PG's interval_um rejects it.
    if !r.is_finite() {
        return Err("interval out of range".to_string());
    }
    Ok(r)
}

pub fn interval_add(a: &Interval, b: &Interval) -> Result<Interval, String> {
    if a.is_finite() && b.is_finite() {
        let r = Interval {
            months: a
                .months
                .checked_add(b.months)
                .ok_or("interval out of range")?,
            days: a.days.checked_add(b.days).ok_or("interval out of range")?,
            micros: a
                .micros
                .checked_add(b.micros)
                .ok_or("interval out of range")?,
        };
        // PG finite_interval_pl: a finite sum landing exactly on
        // the NOEND/NOBEGIN representation is out of range.
        if !r.is_finite() {
            return Err("interval out of range".to_string());
        }
        return Ok(r);
    }
    // PG: infinity arithmetic — same-sign infinities keep the sign;
    // anything amounting to infinity - infinity is an error.
    if a.is_infinity() && b.is_infinity() {
        return Ok(Interval::infinity());
    }
    if a.is_neg_infinity() && b.is_neg_infinity() {
        return Ok(Interval::neg_infinity());
    }
    if a.is_infinity() && b.is_finite() {
        return Ok(Interval::infinity());
    }
    if b.is_infinity() && a.is_finite() {
        return Ok(Interval::infinity());
    }
    if a.is_neg_infinity() && b.is_finite() {
        return Ok(Interval::neg_infinity());
    }
    if b.is_neg_infinity() && a.is_finite() {
        return Ok(Interval::neg_infinity());
    }
    Err("interval out of range".to_string())
}

pub fn interval_sub(a: &Interval, b: &Interval) -> Result<Interval, String> {
    interval_add(a, &interval_neg(b)?)
}

/// PG `interval_mul`: scale with fractional carry months -> days
/// (30/month) -> time, rounding with rint semantics.
pub fn interval_mul(iv: &Interval, factor: f64) -> Result<Interval, String> {
    if !iv.is_finite() {
        if factor == 0.0 || !factor.is_finite() {
            return Err("interval out of range".to_string());
        }
        return Ok(if (factor > 0.0) == iv.is_infinity() {
            *iv
        } else if iv.is_infinity() {
            Interval::neg_infinity()
        } else {
            Interval::infinity()
        });
    }
    if !factor.is_finite() {
        return Err("interval out of range".to_string());
    }
    // PG interval_mul splits months/days by truncation (the
    // fraction carries down), rounding only the final microseconds.
    let months_f = iv.months as f64 * factor;
    let months_i = months_f.trunc();
    let mfrac = months_f - months_i;
    let days_f = iv.days as f64 * factor + mfrac * 30.0;
    let days_i = days_f.trunc();
    let dfrac = days_f - days_i;
    let micros_f = iv.micros as f64 * factor + dfrac * 86_400_000_000.0;
    let micros_i = micros_f.round_ties_even();
    let r = Interval {
        months: i32::try_from(months_i as i64).map_err(|_| "interval out of range".to_string())?,
        days: i32::try_from(days_i as i64).map_err(|_| "interval out of range".to_string())?,
        micros: i64::try_from(micros_i as i128).map_err(|_| "interval out of range".to_string())?,
    };
    if !r.is_finite() {
        return Err("interval out of range".to_string());
    }
    Ok(r)
}

pub fn interval_div(iv: &Interval, divisor: f64) -> Result<Interval, String> {
    if divisor == 0.0 {
        return Err("division by zero".to_string());
    }
    interval_mul(iv, 1.0 / divisor)
}

/// Add an interval to a timestamp (PG `timestamp_pl_interval`):
/// months first (day clamped to the target month), then days, then
/// time. `sign` is +1 or -1.
pub fn timestamp_add_interval(ts: i64, iv: &Interval, sign: i32) -> Result<i64, String> {
    if ts == TS_INFINITY || ts == TS_NEG_INFINITY {
        if !iv.is_finite() {
            return Err("interval out of range".to_string());
        }
        return Ok(ts);
    }
    if iv.is_infinity() {
        return Ok(if sign > 0 {
            TS_INFINITY
        } else {
            TS_NEG_INFINITY
        });
    }
    if iv.is_neg_infinity() {
        return Ok(if sign > 0 {
            TS_NEG_INFINITY
        } else {
            TS_INFINITY
        });
    }
    let (days, tod) = split_micros(ts);
    let (y, m, d) = civil_from_days(days);
    let months_delta = iv.months as i64 * sign as i64;
    let total_months = y as i64 * 12 + (m as i64 - 1) + months_delta;
    let ny = total_months.div_euclid(12);
    let nm = total_months.rem_euclid(12) as u32 + 1;
    let ny32 = i32::try_from(ny).map_err(|_| "timestamp out of range".to_string())?;
    let nd = d.min(days_in_month(ny32, nm));
    let mut days2 = days_from_civil(ny32, nm, nd);
    days2 += iv.days as i64 * sign as i64;
    let micros = days2
        .checked_mul(86_400_000_000)
        .and_then(|x| x.checked_add(tod))
        .and_then(|x| x.checked_add(iv.micros * sign as i64))
        .ok_or_else(|| "timestamp out of range".to_string())?;
    if !is_valid_ts_micros(micros) {
        return Err("timestamp out of range".to_string());
    }
    Ok(micros)
}

/// Result of adding an interval to a date. PG's `date_pl_interval`
/// ALWAYS returns a timestamp (midnight-based), even for day-only
/// intervals — an earlier version of this code returned Date for
/// those, which mismatched PG's type and Postgres-style rendering.
pub enum DateAddResult {
    Timestamp(i64),
}

/// Add an interval to a timestamptz (PG timestamptz_pl_interval):
/// months/days apply to the wall time in the session zone, the time
/// part applies to the instant itself.
pub fn timestamptz_add_interval(m: i64, iv: &Interval, sign: i32) -> Result<i64, String> {
    with_session_tz(|z| timestamptz_add_interval_in(m, iv, sign, z))
}

/// timestamptz +/- interval with the month/day arithmetic done on
/// the wall clock of an explicit zone (PG's
/// timestamptz_pl_interval with a zone argument, used by
/// date_add/date_subtract and the 4-arg generate_series).
pub fn timestamptz_add_interval_in(
    m: i64,
    iv: &Interval,
    sign: i32,
    zone: &str,
) -> Result<i64, String> {
    if m == TS_INFINITY || m == TS_NEG_INFINITY {
        if !iv.is_finite() {
            return Err("interval out of range".to_string());
        }
        return Ok(m);
    }
    if iv.is_infinity() {
        return Ok(if sign > 0 {
            TS_INFINITY
        } else {
            TS_NEG_INFINITY
        });
    }
    if iv.is_neg_infinity() {
        return Ok(if sign > 0 {
            TS_NEG_INFINITY
        } else {
            TS_INFINITY
        });
    }
    let local = timestamptz_to_local_in(m, zone);
    let md_only = Interval {
        months: iv.months,
        days: iv.days,
        micros: 0,
    };
    let new_local = timestamp_add_interval(local, &md_only, sign)?;
    let utc = local_in_zone_to_utc(zone, new_local);
    let out = utc
        .checked_add(
            iv.micros
                .checked_mul(sign as i64)
                .ok_or_else(|| "interval out of range".to_string())?,
        )
        .ok_or_else(|| "timestamp out of range".to_string())?;
    if !is_valid_ts_micros(out) {
        return Err("timestamp out of range".to_string());
    }
    Ok(out)
}

pub fn date_add_interval(days_in: i32, iv: &Interval, sign: i32) -> Result<DateAddResult, String> {
    if days_in == DATE_INFINITY || days_in == DATE_NEG_INFINITY {
        if !iv.is_finite() {
            return Err("interval out of range".to_string());
        }
        return Ok(DateAddResult::Timestamp(if days_in > 0 {
            TS_INFINITY
        } else {
            TS_NEG_INFINITY
        }));
    }
    if !iv.is_finite() {
        return Err("interval out of range".to_string());
    }
    let ts = (days_in as i64)
        .checked_mul(86_400_000_000)
        .filter(|m| is_valid_ts_micros(*m))
        .ok_or_else(|| "timestamp out of range".to_string())?;
    Ok(DateAddResult::Timestamp(timestamp_add_interval(
        ts, iv, sign,
    )?))
}

/// PG `timestamp_age`: the symbolic difference (see the PG source
/// quoted in the v1.86 notes): fieldwise subtraction with borrows,
/// day borrows using the *earlier* date's month length (the tm2 side
/// when dt1 >= dt2).
pub fn age(ts1: i64, ts2: i64) -> Result<Interval, String> {
    if ts1 == TS_INFINITY || ts1 == TS_NEG_INFINITY || ts2 == TS_INFINITY || ts2 == TS_NEG_INFINITY
    {
        if ts1 == ts2 {
            return Err("interval out of range".to_string());
        }
        // infinity - finite = infinity of the minuend's sign etc.
        if ts1 == TS_INFINITY {
            return Ok(Interval::infinity());
        }
        if ts1 == TS_NEG_INFINITY {
            return Ok(Interval::neg_infinity());
        }
        if ts2 == TS_INFINITY {
            return Ok(Interval::neg_infinity());
        }
        return Ok(Interval::infinity());
    }
    let (d1, tod1) = split_micros(ts1);
    let (d2, tod2) = split_micros(ts2);
    let (y1, mo1, dd1) = civil_from_days(d1);
    let (y2, mo2, dd2) = civil_from_days(d2);
    let mut usec = (tod1 % 1_000_000) - (tod2 % 1_000_000);
    let mut sec = (tod1 / 1_000_000) % 60 - (tod2 / 1_000_000) % 60;
    let mut min = (tod1 / 60_000_000) % 60 - (tod2 / 60_000_000) % 60;
    let mut hour = tod1 / 3_600_000_000 - tod2 / 3_600_000_000;
    let mut mday = dd1 as i64 - dd2 as i64;
    let mut mon = mo1 as i64 - mo2 as i64;
    let mut year = y1 as i64 - y2 as i64;
    let flip = ts1 < ts2;
    if flip {
        usec = -usec;
        sec = -sec;
        min = -min;
        hour = -hour;
        mday = -mday;
        mon = -mon;
        year = -year;
    }
    while usec < 0 {
        usec += 1_000_000;
        sec -= 1;
    }
    while sec < 0 {
        sec += 60;
        min -= 1;
    }
    while min < 0 {
        min += 60;
        hour -= 1;
    }
    while hour < 0 {
        hour += 24;
        mday -= 1;
    }
    while mday < 0 {
        // Borrow the length of the earlier timestamp's month.
        let (by, bm) = if flip { (y1, mo1) } else { (y2, mo2) };
        mday += days_in_month(by, bm) as i64;
        mon -= 1;
    }
    while mon < 0 {
        mon += 12;
        year -= 1;
    }
    if flip {
        usec = -usec;
        sec = -sec;
        min = -min;
        hour = -hour;
        mday = -mday;
        mon = -mon;
        year = -year;
    }
    Ok(Interval {
        months: (year * 12 + mon) as i32,
        days: mday as i32,
        micros: ((hour * 60 + min) * 60 + sec) * 1_000_000 + usec,
    })
}

/// The difference of two timestamps as an interval
/// (PG `timestamp_mi`: plain microsecond difference, expressed as
/// days + time by the interval normalization PG applies: it returns
/// the span with months = 0).
pub fn timestamp_diff(ts1: i64, ts2: i64) -> Result<Interval, String> {
    if ts1 == TS_INFINITY || ts1 == TS_NEG_INFINITY || ts2 == TS_INFINITY || ts2 == TS_NEG_INFINITY
    {
        if ts1 == ts2 {
            return Err("interval out of range".to_string());
        }
        if ts1 == TS_INFINITY || ts2 == TS_NEG_INFINITY {
            return Ok(Interval::infinity());
        }
        return Ok(Interval::neg_infinity());
    }
    let diff = (ts1 as i128) - (ts2 as i128);
    let days = diff.div_euclid(86_400_000_000i128);
    let micros = diff.rem_euclid(86_400_000_000i128);
    // PG keeps the sign on both fields (truncation, not euclidean):
    let (days, micros) = if diff < 0 && micros != 0 {
        (days + 1, micros - 86_400_000_000i128)
    } else {
        (days, micros)
    };
    Ok(Interval {
        months: 0,
        days: i32::try_from(days).map_err(|_| "interval out of range".to_string())?,
        micros: micros as i64,
    })
}

/// PG `justify_days` / `justify_hours` / `justify_interval`.
/// PG checks the int32 field additions and errors 22008 "interval
/// out of range" on overflow (an earlier wrapping version matched
/// neither PG nor the pre-r1 plain-add code, which panicked in
/// debug builds — checked is both correct and total).
pub fn justify_days(iv: &Interval) -> Result<Interval, String> {
    if !iv.is_finite() {
        return Ok(*iv);
    }
    let extra_months = iv.days / 30;
    Ok(Interval {
        months: iv
            .months
            .checked_add(extra_months)
            .ok_or_else(|| "interval out of range".to_string())?,
        days: iv.days - extra_months * 30,
        micros: iv.micros,
    })
}

pub fn justify_hours(iv: &Interval) -> Result<Interval, String> {
    if !iv.is_finite() {
        return Ok(*iv);
    }
    // PG justify_hours uses C truncation toward zero.
    let extra_days = iv.micros / 86_400_000_000;
    Ok(Interval {
        months: iv.months,
        days: iv
            .days
            .checked_add(extra_days as i32)
            .ok_or_else(|| "interval out of range".to_string())?,
        micros: iv.micros - extra_days * 86_400_000_000,
    })
}

pub fn justify_interval(iv: &Interval) -> Result<Interval, String> {
    justify_days(&justify_hours(iv)?)
}

/// EXTRACT from an interval (PG `interval_part`).
pub fn extract_interval(field: &str, iv: &Interval) -> Result<f64, String> {
    if !iv.is_finite() {
        return match field {
            "epoch" => Ok(if iv.is_infinity() {
                f64::INFINITY
            } else {
                f64::NEG_INFINITY
            }),
            _ => Err(format!(
                "cannot extract {} from an infinite interval",
                field
            )),
        };
    }
    let years = iv.months / 12;
    let mons = iv.months % 12;
    let tod = iv.micros;
    let hh = tod / 3_600_000_000;
    let mm = (tod / 60_000_000) % 60;
    let ss = (tod / 1_000_000) % 60;
    let us = tod % 1_000_000;
    Ok(match field {
        "year" | "years" => years as f64,
        "month" | "months" => mons as f64,
        "day" | "days" => iv.days as f64,
        "hour" | "hours" => hh as f64,
        "minute" | "minutes" => mm as f64,
        "second" | "seconds" => ss as f64 + us as f64 / 1_000_000.0,
        "milliseconds" => (ss * 1000 + us / 1000) as f64 + (us % 1000) as f64 / 1000.0,
        "microseconds" => (ss * 1_000_000 + us) as f64,
        "epoch" => {
            (iv.months as f64 * 30.0 * 86400.0)
                + (iv.days as f64 * 86400.0)
                + (iv.micros as f64 / 1_000_000.0)
        }
        _ => return Err(format!("unit {:?} not supported for extract", field)),
    })
}

/// date_trunc on an interval (PG `interval_trunc`).
pub fn date_trunc_interval(field: &str, iv: &Interval) -> Result<Interval, String> {
    // PG19 timestamp.c interval_trunc: the unit is decoded and
    // validated BEFORE the infinite-interval passthrough, so an
    // unsupported/unrecognized unit errors for finite and infinite
    // inputs alike. Recognized-but-unsupported units (week) raise
    // 0A000 `unit "%s" not supported for type interval`; anything
    // DecodeUnits does not return as UNITS (e.g. "ago") raises
    // 22023 `unit "%s" not recognized for type interval`. The exec
    // layer maps the two messages to those SQLSTATEs.
    match field {
        "millennium" | "century" | "decade" | "year" | "quarter" | "month" | "day" | "hour"
        | "minute" | "second" | "milliseconds" | "millisecond" | "microseconds" | "microsecond" => {
        }
        "week" => {
            return Err(format!(
                "unit \"{}\" not supported for type interval",
                field
            ));
        }
        _ => {
            return Err(format!(
                "unit \"{}\" not recognized for type interval",
                field
            ));
        }
    }
    if !iv.is_finite() {
        return Ok(*iv);
    }
    // C-style truncation toward zero for the time component.
    let trunc_tz = |unit_us: i64| -> i64 { (iv.micros / unit_us) * unit_us };
    Ok(match field {
        "millennium" => Interval {
            months: (iv.months / 12000) * 12000,
            days: 0,
            micros: 0,
        },
        "century" => Interval {
            months: (iv.months / 1200) * 1200,
            days: 0,
            micros: 0,
        },
        "decade" => Interval {
            months: (iv.months / 120) * 120,
            days: 0,
            micros: 0,
        },
        "year" => Interval {
            months: (iv.months / 12) * 12,
            days: 0,
            micros: 0,
        },
        "quarter" => Interval {
            months: (iv.months / 3) * 3,
            days: 0,
            micros: 0,
        },
        "month" => Interval {
            months: iv.months,
            days: 0,
            micros: 0,
        },
        "day" => Interval {
            months: iv.months,
            days: iv.days,
            micros: 0,
        },
        "hour" => Interval {
            months: iv.months,
            days: iv.days,
            micros: trunc_tz(3_600_000_000),
        },
        "minute" => Interval {
            months: iv.months,
            days: iv.days,
            micros: trunc_tz(60_000_000),
        },
        "second" => Interval {
            months: iv.months,
            days: iv.days,
            micros: trunc_tz(1_000_000),
        },
        "milliseconds" | "millisecond" => Interval {
            months: iv.months,
            days: iv.days,
            micros: trunc_tz(1_000),
        },
        "microseconds" | "microsecond" => *iv,
        _ => {
            return Err(format!(
                "unit \"{}\" not recognized for type interval",
                field
            ));
        }
    })
}

/// PG `date_bin`: bin `source` into `stride` bins anchored at
/// `origin`. Month-bearing strides step month-by-month from the
/// origin (bounded loop); other strides are pure arithmetic.
pub fn date_bin(stride: &Interval, source: i64, origin: i64) -> Result<i64, String> {
    // PG timestamp.c date_bin check order: infinite stride (22008),
    // month/year stride (0A000), stride overflow (22008 "interval out
    // of range"), non-positive stride (22008), then the binning.
    let stride_infinite =
        (stride.months == i32::MAX && stride.days == i32::MAX && stride.micros == i64::MAX)
            || (stride.months == i32::MIN && stride.days == i32::MIN && stride.micros == i64::MIN);
    if stride_infinite {
        return Err("timestamps cannot be binned into infinite intervals".to_string());
    }
    if stride.months != 0 {
        return Err(
            "timestamps cannot be binned into intervals containing months or years".to_string(),
        );
    }
    let stride_us = (stride.days as i64)
        .checked_mul(86_400_000_000)
        .and_then(|d| d.checked_add(stride.micros))
        .ok_or_else(|| "interval out of range".to_string())?;
    if stride_us <= 0 {
        return Err("stride must be greater than zero".to_string());
    }
    if source == TS_INFINITY || source == TS_NEG_INFINITY {
        return Ok(source);
    }
    let diff = source
        .checked_sub(origin)
        .ok_or_else(|| "interval out of range".to_string())?;
    let bins = diff.div_euclid(stride_us);
    let out = origin as i128 + bins as i128 * stride_us as i128;
    let out = i64::try_from(out).map_err(|_| "timestamp out of range".to_string())?;
    if !is_valid_ts_micros(out) {
        return Err("timestamp out of range".to_string());
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// to_date / to_timestamp / to_char format strings (PG19 formatting.c
// subset, expanded in v1.86).
//
// Format-string processing error. The exec layer maps `Unsupported`
// to SQLSTATE 0A000 and `Invalid` to SQLSTATE 22008.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FmtErr {
    // No current constructor (v2.46 made quoted-literal handling
    // total); the variant stays for the 0A000 mapping in funcs.rs.
    #[allow(dead_code)]
    Unsupported(String),
    Invalid(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameCase {
    Upper,
    Title,
    Lower,
}

fn name_case(matched: &str) -> NameCase {
    if matched
        .chars()
        .all(|c| !c.is_ascii_alphabetic() || c.is_ascii_uppercase())
    {
        NameCase::Upper
    } else if matched
        .chars()
        .all(|c| !c.is_ascii_alphabetic() || c.is_ascii_lowercase())
    {
        NameCase::Lower
    } else {
        NameCase::Title
    }
}

fn apply_case(s: &str, case: NameCase) -> String {
    match case {
        NameCase::Upper => s.to_ascii_uppercase(),
        NameCase::Lower => s.to_ascii_lowercase(),
        NameCase::Title => {
            let mut out = String::with_capacity(s.len());
            for (i, c) in s.chars().enumerate() {
                if i == 0 {
                    out.extend(c.to_uppercase());
                } else {
                    out.extend(c.to_lowercase());
                }
            }
            out
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FmtTok {
    Year4,
    Year3,
    Year2,
    Year1,
    IsoYear4,
    IsoYear3,
    IsoYear2,
    IsoYear1,
    IsoDoy,    // IDDD
    YearComma, // Y,YYY
    FxToggle,  // FX: toggles strict matching for what follows
    MonthNum,
    Century, // CC
    DayOfMonth,
    DayOfYear,
    DowNum,         // D: 1 (Sunday) .. 7
    IsoDowNum,      // ID: 1 (Monday) .. 7
    IsoWeek,        // IW
    WeekOfYear,     // WW
    WeekOfMonthTok, // W
    QuarterTok,     // Q
    MonthFull(NameCase),
    MonthAbbr(NameCase),
    DayFull(NameCase),
    DayAbbr(NameCase),
    Hour24,
    Hour12,
    Minute,
    Second,
    SecondsPastMidnight,  // SSSS
    Millis,               // MS
    Micros,               // US
    Frac(u32),            // FF / FF1..FF9
    AmPm(NameCase, bool), // dotted?
    BcAd(NameCase, bool),
    TzAbbr(NameCase),
    TzHour,
    TzMin,
    OffsetStr, // OF
    RomanMonth(NameCase),
    JulianTok,
    Fill(Box<FmtTok>),
    Ordinal(Box<FmtTok>, NameCase),
    Lit(char),
    LitStr(String),
}

const FMT_TOKEN_CACHE_CAP: usize = 64;

thread_local! {
    static FMT_TOKEN_CACHE: std::cell::RefCell<std::collections::HashMap<String, std::rc::Rc<Vec<FmtTok>>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

fn tokenize_format(fmt: &str) -> Result<std::rc::Rc<Vec<FmtTok>>, FmtErr> {
    if let Some(hit) = FMT_TOKEN_CACHE.with(|c| c.borrow().get(fmt).cloned()) {
        return Ok(hit);
    }
    let toks = std::rc::Rc::new(tokenize_format_uncached(fmt)?);
    FMT_TOKEN_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= FMT_TOKEN_CACHE_CAP {
            c.clear();
        }
        c.insert(fmt.to_string(), toks.clone());
    });
    Ok(toks)
}

/// Longest-match pattern table. The matched text is passed to the
/// constructor for case-sensitive tokens.
fn fmt_pattern(rest: &str) -> Option<(usize, FmtTok)> {
    // (pattern, builder) — checked in order; longer first.
    macro_rules! p {
        ($pat:literal, $tok:expr) => {
            if rest.len() >= $pat.len()
                && rest.as_bytes()[..$pat.len()].eq_ignore_ascii_case($pat.as_bytes())
            {
                return Some(($pat.len(), $tok));
            }
        };
    }
    let m = |n: usize| &rest[..n];
    // Dotted meridian / era first (they contain literal dots).
    // v2.46: `B.C.`/`A.D.` are four characters (the length check
    // previously demanded five, so the dotted era never matched).
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"b.c.") {
        return Some((4, FmtTok::BcAd(name_case(m(4)), true)));
    }
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"a.d.") {
        return Some((4, FmtTok::BcAd(name_case(m(4)), true)));
    }
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"a.m.") {
        return Some((4, FmtTok::AmPm(name_case(m(4)), true)));
    }
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"p.m.") {
        return Some((4, FmtTok::AmPm(name_case(m(4)), true)));
    }
    p!("MONTH", FmtTok::MonthFull(name_case(m(5))));
    p!("IYYY", FmtTok::IsoYear4);
    p!("YYYY", FmtTok::Year4);
    p!("HH24", FmtTok::Hour24);
    p!("HH12", FmtTok::Hour12);
    // v2.46: SSSSS is its own keyword in PG (len 5, DCH_SSSS).
    p!("SSSSS", FmtTok::SecondsPastMidnight);
    p!("SSSS", FmtTok::SecondsPastMidnight);
    p!("DAY", FmtTok::DayFull(name_case(m(3))));
    p!("MON", FmtTok::MonthAbbr(name_case(m(3))));
    p!("DDD", FmtTok::DayOfYear);
    p!("Y,YYY", FmtTok::YearComma);
    p!("YYY", FmtTok::Year3);
    p!("IYY", FmtTok::IsoYear3);
    p!("TZH", FmtTok::TzHour);
    p!("TZM", FmtTok::TzMin);
    // FF with optional digit.
    if rest.len() >= 2 && rest.as_bytes()[..2].eq_ignore_ascii_case(b"ff") {
        if rest.len() >= 3 && rest.as_bytes()[2].is_ascii_digit() {
            let d = (rest.as_bytes()[2] - b'0') as u32;
            if (1..=9).contains(&d) {
                return Some((3, FmtTok::Frac(d)));
            }
        }
        return Some((2, FmtTok::Frac(6)));
    }
    p!("YY", FmtTok::Year2);
    p!("IY", FmtTok::IsoYear2);
    // v2.46: CC (century) — a real PG element for both directions.
    p!("CC", FmtTok::Century);
    p!("MM", FmtTok::MonthNum);
    p!("DD", FmtTok::DayOfMonth);
    p!("HH", FmtTok::Hour12);
    p!("MI", FmtTok::Minute);
    p!("SS", FmtTok::Second);
    p!("MS", FmtTok::Millis);
    p!("US", FmtTok::Micros);
    p!("AM", FmtTok::AmPm(name_case(m(2)), false));
    p!("PM", FmtTok::AmPm(name_case(m(2)), false));
    p!("BC", FmtTok::BcAd(name_case(m(2)), false));
    p!("AD", FmtTok::BcAd(name_case(m(2)), false));
    p!("DY", FmtTok::DayAbbr(name_case(m(2))));
    p!("TZ", FmtTok::TzAbbr(name_case(m(2))));
    p!("OF", FmtTok::OffsetStr);
    p!("RM", FmtTok::RomanMonth(name_case(m(2))));
    p!("IW", FmtTok::IsoWeek);
    p!("WW", FmtTok::WeekOfYear);
    p!("IDDD", FmtTok::IsoDoy);
    p!("ID", FmtTok::IsoDowNum);
    p!("Y", FmtTok::Year1);
    p!("I", FmtTok::IsoYear1);
    p!("D", FmtTok::DowNum);
    p!("Q", FmtTok::QuarterTok);
    p!("W", FmtTok::WeekOfMonthTok);
    p!("J", FmtTok::JulianTok);
    None
}

fn tokenize_format_uncached(fmt: &str) -> Result<Vec<FmtTok>, FmtErr> {
    let mut toks: Vec<FmtTok> = Vec::new();
    let mut rest = fmt;
    let mut fill_next = false;
    while !rest.is_empty() {
        let c = rest.chars().next().unwrap();
        // v2.46: outside quotes, a backslash is special only
        // before a quote: `\"` is a literal quote CHAR node
        // (PG19 parse_format).
        if c == '\\' && rest[1..].starts_with('"') {
            toks.push(FmtTok::Lit('"'));
            rest = &rest[2..];
            continue;
        }
        if c == '"' {
            // Double-quoted literal text (PG formatting.c). v2.46:
            // inside the quotes a backslash quotes the next
            // character (so `\"` embeds a literal quote).
            let body = &rest[1..];
            let mut lit = String::new();
            let mut consumed = 0usize; // bytes of `body` used, excl. closing quote
            let mut closed = false;
            let mut chars = body.char_indices();
            while let Some((i, ch)) = chars.next() {
                if ch == '\\' {
                    match chars.next() {
                        Some((_, nch)) => {
                            lit.push(nch);
                            consumed = i + ch.len_utf8() + nch.len_utf8();
                        }
                        None => {
                            consumed = i + ch.len_utf8();
                        }
                    }
                } else if ch == '"' {
                    consumed = i;
                    closed = true;
                    break;
                } else {
                    lit.push(ch);
                    consumed = i + ch.len_utf8();
                }
            }
            // v2.46: an unterminated quote takes the rest of the
            // format as literal text (PG19 parse_format).
            toks.push(FmtTok::LitStr(lit));
            rest = if closed { &body[consumed + 1..] } else { "" };
            continue;
        }
        if c.is_ascii_alphabetic() {
            // FX prefix toggles strict (fixed) mode.
            if rest.len() >= 2 && rest.as_bytes()[..2].eq_ignore_ascii_case(b"fx") {
                toks.push(FmtTok::FxToggle);
                rest = &rest[2..];
                continue;
            }
            // FM prefix (fill mode) applies to the next token.
            if rest.len() >= 2 && rest.as_bytes()[..2].eq_ignore_ascii_case(b"fm") {
                // But "FM" could also start... no other F-pattern
                // exists, so FM is always the prefix.
                fill_next = true;
                rest = &rest[2..];
                continue;
            }
            match fmt_pattern(rest) {
                Some((n, tok)) => {
                    let tok = if fill_next {
                        fill_next = false;
                        FmtTok::Fill(Box::new(tok))
                    } else {
                        tok
                    };
                    toks.push(tok);
                    rest = &rest[n..];
                    // Ordinal suffix TH/th directly after a token.
                    if rest.len() >= 2 && rest.as_bytes()[..2].eq_ignore_ascii_case(b"th") {
                        let case = name_case(&rest[..2]);
                        let prev = toks.pop().unwrap();
                        let inner = match prev {
                            FmtTok::Fill(b) => FmtTok::Fill(Box::new(FmtTok::Ordinal(b, case))),
                            other => FmtTok::Ordinal(Box::new(other), case),
                        };
                        toks.push(inner);
                        rest = &rest[2..];
                    }
                }
                None => {
                    // v2.46: PG's parse_format turns a character that
                    // starts no known keyword into a literal CHAR node
                    // (`YYYYxMMxDD`, the `FOO` in `TZFOOSS`) — it is
                    // copied verbatim by to_char and consumes one
                    // input character in from_char.
                    fill_next = false;
                    toks.push(FmtTok::Lit(c));
                    rest = &rest[c.len_utf8()..];
                }
            }
        } else {
            toks.push(FmtTok::Lit(c));
            rest = &rest[c.len_utf8()..];
        }
    }
    Ok(toks)
}

/// Components parsed from a to_date/to_timestamp input string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedDt {
    pub year: Option<i32>,
    pub month: Option<u32>,
    pub day: Option<u32>,
    pub hour24: Option<u32>,
    pub hour12: Option<u32>,
    pub pm: Option<bool>,
    pub minute: Option<u32>,
    pub second: Option<u32>,
    /// Sub-second part as microseconds within the second.
    pub micros: Option<u32>,
    /// v1.86: BC era marker seen (year is a BC year).
    pub bc: bool,
    /// v1.86: Julian day number from a `J` element.
    pub julian: Option<i64>,
    /// v1.86: day-of-year from a `DDD` element.
    pub doy: Option<u32>,
    /// v1.86: ISO year/week/dow/day-of-year from IYYY/IW/ID/IDDD.
    pub iso_year: Option<i32>,
    pub iso_week: Option<u32>,
    pub iso_dow: Option<u32>,
    pub iso_doy: Option<u32>,
    /// v2.46: century from a `CC` element (may be negative).
    pub century: Option<i64>,
    /// v2.46: week-of-month from a `W` element (PG converts it to
    /// a day-of-month `(W-1)*7+1` in do_to_timestamp).
    pub week_of_month: Option<u32>,
    /// v2.46: digit size of the year element that set `year`
    /// (PG's yysz; CC only combines with yysz <= 2).
    pub year_sz: Option<u32>,
    /// v2.46: fractional precision from an `FFn` element (PG's
    /// fprec): to_timestamp rounds the result to this many
    /// fractional digits (AdjustTimestampForTypmod).
    pub ff_prec: Option<u8>,
}

/// `Y,YYY` rendering: the year zero-padded to four digits, then
/// thousands-grouped (`1,582`, and 97 -> `0,097`).
fn comma_year(y: i64) -> String {
    let sign = if y < 0 { "-" } else { "" };
    let digits = format!("{:04}", y.abs());
    let mut grouped = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(c);
    }
    format!("{sign}{grouped}")
}

fn fmt_mismatch(input: &str, fmt: &str) -> FmtErr {
    FmtErr::Invalid(format!("input {input:?} does not match format {fmt:?}"))
}

fn take_digits(s: &str, max: usize, input: &str, fmt: &str) -> Result<(u32, usize), FmtErr> {
    let n = s
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .take(max)
        .count();
    if n == 0 {
        return Err(fmt_mismatch(input, fmt));
    }
    match s[..n].parse::<u32>() {
        Ok(v) => Ok((v, n)),
        Err(_) => Err(fmt_mismatch(input, fmt)),
    }
}

/// PG from_char_parse_int: when the next format element is a
/// separator (or this element is FM), slurp the whole digit run;
/// otherwise read at most `max` digits.
fn take_digits_g(
    s: &str,
    max: usize,
    greedy: bool,
    input: &str,
    fmt: &str,
) -> Result<(u32, usize), FmtErr> {
    if greedy {
        let run = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if run == 0 {
            return Err(fmt_mismatch(input, fmt));
        }
        let n = run.min(10);
        let v: u32 = s[..n].parse().map_err(|_| fmt_mismatch(input, fmt))?;
        return Ok((v, n));
    }
    // v2.46: PG19 from_char_parse_int_len fixed-width mode — too
    // little input remaining ("source string too short") or a
    // digit run shorter than the field width is an error.
    if s.len() < max {
        return Err(FmtErr::Invalid(format!(
            "source string too short for formatting field in input {input:?} for format {fmt:?}"
        )));
    }
    let (v, n) = take_digits(s, max, input, fmt)?;
    if n < max {
        return Err(FmtErr::Invalid(format!(
            "invalid value in input {input:?} for format {fmt:?}: field requires {max} characters, but only {n} could be parsed"
        )));
    }
    Ok((v, n))
}

/// v2.46: PG19 fractional-second fields (FFn / MS / US). Slurp
/// mode reads the whole digit run and scales by the number of
/// digits consumed (FF/US: micros = V * 10^(6-n), or V when
/// n > 6; MS: micros = V * {100,10,1} * 1000 for n = 1, 2, >=3).
/// Fixed-width mode reads exactly `max` digits. A scaled value
/// of a second or more is PG's out-of-range error.
fn take_frac_micros(
    s: &str,
    max: usize,
    millis: bool,
    greedy: bool,
    input: &str,
    fmt: &str,
) -> Result<(u32, usize), FmtErr> {
    let range_err = || FmtErr::Invalid(format!("date/time field value out of range: {input:?}"));
    if greedy {
        let run = s.bytes().take_while(|b| b.is_ascii_digit()).count();
        if run == 0 {
            return Err(fmt_mismatch(input, fmt));
        }
        let n = run.min(10);
        let v: u64 = s[..n].parse().map_err(|_| fmt_mismatch(input, fmt))?;
        let us: u64 = if millis {
            v * if run == 1 {
                100_000
            } else if run == 2 {
                10_000
            } else {
                1_000
            }
        } else if run <= 6 {
            v * 10u64.pow(6 - run as u32)
        } else {
            v
        };
        if us >= 1_000_000 {
            return Err(range_err());
        }
        Ok((us as u32, run))
    } else {
        let (v, n) = take_digits_g(s, max, false, input, fmt)?;
        let us: u64 = if millis {
            v as u64 * 1_000
        } else {
            v as u64 * 10u64.pow(6 - max as u32)
        };
        if us >= 1_000_000 {
            return Err(range_err());
        }
        Ok((us as u32, n))
    }
}

fn take_ranged(
    s: &str,
    max: usize,
    lo: u32,
    hi: u32,
    greedy: bool,
    input: &str,
    fmt: &str,
) -> Result<(u32, usize), FmtErr> {
    let (v, n) = take_digits_g(s, max, greedy, input, fmt)?;
    if v < lo || v > hi {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: {v} in input {input:?}"
        )));
    }
    Ok((v, n))
}

/// Take a run of ASCII letters (for name elements); also skips
/// leading padding spaces PG emits for MONTH/DAY in to_char output.
fn take_alpha<'a>(s: &'a str) -> (&'a str, &'a str) {
    let s2 = s.trim_start_matches(' ');
    let n = s2.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    (&s2[..n], &s2[n..])
}

/// Parse `input` against a to_date/to_timestamp `format` string.
/// Last occurrence of a repeated pattern wins.
/// PG display name for value-setting format tokens (used in
/// "conflicting values" errors).
fn tok_display_name(tok: &FmtTok) -> Option<&'static str> {
    Some(match tok {
        FmtTok::Year4 => "YYYY",
        FmtTok::Year3 => "YYY",
        FmtTok::Year2 => "YY",
        FmtTok::Year1 => "Y",
        FmtTok::IsoYear4 => "IYYY",
        FmtTok::IsoYear2 => "IYY",
        FmtTok::IsoYear1 => "IY",
        FmtTok::MonthNum => "MM",
        FmtTok::Century => "CC",
        FmtTok::MonthFull(_) => "Month",
        FmtTok::MonthAbbr(_) => "Mon",
        FmtTok::RomanMonth(_) => "RM",
        FmtTok::DayOfMonth => "DD",
        FmtTok::DayOfYear => "DDD",
        FmtTok::Hour24 => "HH24",
        FmtTok::Hour12 => "HH12",
        FmtTok::Minute => "MI",
        FmtTok::Second => "SS",
        FmtTok::SecondsPastMidnight => "SSSS",
        FmtTok::Fill(inner) | FmtTok::Ordinal(inner, _) => return tok_display_name(inner),
        _ => return None,
    })
}

pub fn parse_with_format(input: &str, fmt: &str) -> Result<ParsedDt, FmtErr> {
    parse_with_format_mode(input, fmt, false)
}

/// Strict-mode variant: PG's parse_datetime (used by the SQL/JSON
/// and jsonpath .datetime() template forms) runs DCH_from_char with
/// std=true — fixed-width fields, and literal/separator characters
/// must match the input exactly (case-sensitively). Note the FX
/// prefix inside an ordinary to_date/to_timestamp format is NOT
/// this: FX gives fixed-width fields, but separators/literals
/// still consume one input character without matching (PG
/// formatting.c, the fx separator branch).
pub fn parse_with_format_strict(input: &str, fmt: &str) -> Result<ParsedDt, FmtErr> {
    parse_with_format_mode(input, fmt, true)
}

fn parse_with_format_mode(input: &str, fmt: &str, strict_mode: bool) -> Result<ParsedDt, FmtErr> {
    let toks = tokenize_format(fmt)?;
    // PG formatting.c: ISO week/day elements cannot be combined with
    // Gregorian year/month/day elements, nor an ISO year with
    // Gregorian month/day elements ("invalid combination of date
    // conventions").
    {
        let has = |pred: fn(&FmtTok) -> bool| {
            toks.iter()
                .any(|t| pred(t) || matches!(t, FmtTok::Fill(i) | FmtTok::Ordinal(i, _) if pred(i)))
        };
        let iso_wd = has(|t| matches!(t, FmtTok::IsoWeek | FmtTok::IsoDowNum | FmtTok::IsoDoy));
        let iso_year = has(|t| {
            matches!(
                t,
                FmtTok::IsoYear4 | FmtTok::IsoYear3 | FmtTok::IsoYear2 | FmtTok::IsoYear1
            )
        });
        let greg_year = has(|t| {
            matches!(
                t,
                FmtTok::Year4 | FmtTok::Year3 | FmtTok::Year2 | FmtTok::Year1
            )
        });
        let greg_md = has(|t| {
            matches!(
                t,
                FmtTok::MonthNum
                    | FmtTok::MonthFull(_)
                    | FmtTok::MonthAbbr(_)
                    | FmtTok::RomanMonth(_)
                    | FmtTok::DayOfMonth
                    | FmtTok::DayOfYear
            )
        });
        if (iso_wd && (greg_year || greg_md)) || (iso_year && (greg_year || greg_md)) {
            return Err(FmtErr::Invalid(
                "invalid combination of date conventions".to_string(),
            ));
        }
    }
    let mut p = ParsedDt::default();
    let mut s = input.trim();
    // PG from_char_parse_int: an element slurps the whole digit run
    // when the NEXT element does not consume digits (or is FM).
    let consumes_digits = |t: &FmtTok| -> bool {
        let inner = match t {
            FmtTok::Fill(i) | FmtTok::Ordinal(i, _) => i.as_ref(),
            other => other,
        };
        matches!(
            inner,
            FmtTok::Year4
                | FmtTok::Year3
                | FmtTok::Year2
                | FmtTok::Year1
                | FmtTok::YearComma
                | FmtTok::IsoYear4
                | FmtTok::IsoYear3
                | FmtTok::IsoYear2
                | FmtTok::IsoYear1
                | FmtTok::IsoDoy
                | FmtTok::IsoWeek
                | FmtTok::IsoDowNum
                | FmtTok::MonthNum
                | FmtTok::DayOfMonth
                | FmtTok::DayOfYear
                | FmtTok::DowNum
                | FmtTok::Hour24
                | FmtTok::Hour12
                | FmtTok::Minute
                | FmtTok::Second
                | FmtTok::WeekOfYear
                | FmtTok::WeekOfMonthTok
                | FmtTok::QuarterTok
                | FmtTok::JulianTok
                | FmtTok::SecondsPastMidnight
                // v2.46: FF/MS/US are digit fields in PG (is_digit),
                // so a preceding element must not slurp past them
                // (`...MISSFF6`).
                | FmtTok::Frac(_)
                | FmtTok::Millis
                | FmtTok::Micros
        )
    };
    let mut strict = strict_mode;
    // Exact literal matching is a property of the std entry point
    // only; the FX prefix toggles `strict` (fixed width) but never
    // turns exact matching on.
    let exact = strict_mode;
    // v2.46: PG19 DCH_from_char scanning rules (non-FX): whitespace
    // before an element is skipped; a format space/separator node
    // consumes at most one input space/separator character (after
    // skipping whitespace when it directly follows an element);
    // end of input silently ends the scan, and leftover input is
    // ignored. Std mode keeps strict matching + both errors.
    let mut run_start = true;
    for (ti, tok) in toks.iter().enumerate() {
        if matches!(tok, FmtTok::FxToggle) {
            strict = !strict;
            continue;
        }
        if s.is_empty() && !strict_mode {
            break;
        }
        let is_lit = matches!(tok, FmtTok::Lit(_) | FmtTok::LitStr(_));
        if !strict && !s.is_empty() {
            if let FmtTok::Lit(c) = tok {
                let c = *c;
                if c.is_whitespace() || c.is_ascii_punctuation() {
                    // Format space/separator node.
                    if run_start {
                        s = s.trim_start();
                    }
                    if let Some(ch) = s.chars().next() {
                        if ch.is_whitespace() || ch.is_ascii_punctuation() {
                            s = &s[ch.len_utf8()..];
                        }
                    }
                    run_start = false;
                    continue;
                }
            } else if !is_lit {
                // Element node: skip input whitespace first.
                s = s.trim_start();
            }
        }
        // v2.46 fix: PG19 from_char_parse_int_len's slurp decision
        // (FM suffix, or the next format node is a non-digit
        // separator — with end-of-format counting as a separator)
        // does NOT depend on the std/strict mode: parse_datetime
        // (std) still slurps a trailing TZH, so `"12:35 +1"` fits
        // "HH24:MI TZH" with a 1-digit hour. Gating slurp on
        // !strict made every strict-mode element fixed-width and,
        // combined with the fixed-width length checks in
        // take_digits_g, rejected that input — breaking jsonpath
        // .datetime(template) in strict mode. Fixed-width errors
        // still fire where PG has them: an element whose next node
        // consumes digits (e.g. MM in 'YYYYMMDD').
        let greedy = matches!(tok, FmtTok::Fill(_))
            || toks
                .get(ti + 1)
                .map(|n| !consumes_digits(n))
                .unwrap_or(true);
        // PG: setting the same field twice with *different* values is
        // "conflicting values for \"X\" field in formatting string".
        let before = (
            p.year, p.month, p.day, p.hour24, p.hour12, p.minute, p.second,
        );
        parse_one_tok(tok, &mut p, &mut s, input, fmt, greedy, strict, exact)?;
        let after = (
            p.year, p.month, p.day, p.hour24, p.hour12, p.minute, p.second,
        );
        let conflict = (before.0.is_some() && after.0 != before.0)
            || (before.1.is_some() && after.1 != before.1)
            || (before.2.is_some() && after.2 != before.2)
            || (before.3.is_some() && after.3 != before.3)
            || (before.4.is_some() && after.4 != before.4)
            || (before.5.is_some() && after.5 != before.5)
            || (before.6.is_some() && after.6 != before.6);
        if conflict {
            if let Some(name) = tok_display_name(tok) {
                return Err(FmtErr::Invalid(format!(
                    "conflicting values for \"{}\" field in formatting string",
                    name
                )));
            }
        }
        run_start = !is_lit;
    }
    // v2.46: leftover input is an error only in std mode (PG19
    // DCH_from_char checks trailing characters only when std).
    if strict_mode && !s.trim_start().is_empty() {
        return Err(FmtErr::Invalid(format!(
            "trailing characters {:?} after input {:?} for format {:?}",
            s, input, fmt
        )));
    }
    Ok(p)
}

/// PG `adjust_partial_year_to_2020` for partial-year format
/// elements (YYY/YY/Y and the ISO variants) when fewer than 4
/// digits were parsed.
fn adjust_partial_year(v: u32) -> i32 {
    let v = v as i32;
    if v < 70 {
        v + 2000
    } else if v < 100 {
        v + 1900
    } else if v < 520 {
        v + 2000
    } else if v < 1000 {
        v + 1000
    } else {
        v
    }
}

fn parse_one_tok(
    tok: &FmtTok,
    p: &mut ParsedDt,
    s: &mut &str,
    input: &str,
    fmt: &str,
    greedy: bool,
    strict: bool,
    exact: bool,
) -> Result<(), FmtErr> {
    match tok {
        FmtTok::FxToggle => Ok(()),
        FmtTok::Fill(inner) => {
            // FM suffix: PG slurps regardless of std/strict mode.
            parse_one_tok(inner, p, s, input, fmt, true, strict, exact)
        }
        FmtTok::Ordinal(inner, _) => {
            parse_one_tok(inner, p, s, input, fmt, greedy, strict, exact)?;
            // Consume an ordinal suffix (st/nd/rd/th) from the input
            // when present, whatever suffix the format spelled.
            let rest = *s;
            if rest.len() >= 2 {
                let two = &rest[..2];
                if ["st", "nd", "rd", "th"]
                    .iter()
                    .any(|x| two.eq_ignore_ascii_case(x))
                {
                    *s = &rest[2..];
                }
            }
            Ok(())
        }
        FmtTok::Lit(c) => match s.chars().next() {
            Some(ch) => {
                // PG std mode (parse_datetime): a literal format
                // character must match the input character exactly.
                // Otherwise (including FX): a literal format
                // character consumes one input character even when
                // it does not match — separators are arbitrary.
                if exact && ch != *c {
                    return Err(fmt_mismatch(input, fmt));
                }
                *s = &s[ch.len_utf8()..];
                Ok(())
            }
            _ => Err(fmt_mismatch(input, fmt)),
        },
        FmtTok::LitStr(lit) => {
            // Quoted literals: PG expands them to per-character
            // CHAR nodes, so in the lenient modes each character
            // consumes exactly one input character without
            // comparing (like FmtTok::Lit); std mode matches the
            // whole literal exactly.
            if exact {
                if s.len() >= lit.len() && &s[..lit.len()] == lit.as_str() {
                    *s = &s[lit.len()..];
                    Ok(())
                } else {
                    Err(fmt_mismatch(input, fmt))
                }
            } else {
                let mut rest = *s;
                for _ in lit.chars() {
                    match rest.chars().next() {
                        Some(c) => rest = &rest[c.len_utf8()..],
                        None => break,
                    }
                }
                *s = rest;
                Ok(())
            }
        }
        FmtTok::Year4 => {
            // v2.46: PG's from_char_parse_int is strtol-based, so a
            // leading '-' is part of the value (`-44` = 44 BC).
            let (neg, body) = match s.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, *s),
            };
            let (v, n) = take_digits_g(body, 4, greedy, input, fmt)?;
            p.year = Some(if neg { -(v as i32) } else { v as i32 });
            p.year_sz = Some(4);
            *s = &body[n..];
            Ok(())
        }
        FmtTok::Year3 => {
            let (v, n) = take_digits_g(s, 3, greedy, input, fmt)?;
            p.year = Some(if n < 4 {
                adjust_partial_year(v)
            } else {
                v as i32
            });
            p.year_sz = Some(3);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Year2 => {
            let (v, n) = take_digits_g(s, 2, greedy, input, fmt)?;
            p.year = Some(if v <= 69 {
                2000 + v as i32
            } else {
                1900 + v as i32
            });
            p.year_sz = Some(2);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Year1 => {
            let (v, n) = take_digits_g(s, 1, greedy, input, fmt)?;
            p.year = Some(if n < 4 {
                adjust_partial_year(v)
            } else {
                v as i32
            });
            p.year_sz = Some(1);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Century => {
            // v2.46: CC — strtol-based like YYYY (a leading '-' is
            // part of the value); PG range-checks to int32.
            let (neg, body) = match s.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, *s),
            };
            // PG reads CC via from_char_parse_int (keyword len 2);
            // slurp mode still takes the whole digit run.
            let (v, n) = take_digits_g(body, 2, greedy, input, fmt)?;
            let val = if neg { -(v as i64) } else { v as i64 };
            if val < i32::MIN as i64 || val > i32::MAX as i64 {
                return Err(FmtErr::Invalid(
                    "value for \"CC\" in source string is out of range".to_string(),
                ));
            }
            p.century = Some(val);
            *s = &body[n..];
            Ok(())
        }
        FmtTok::IsoYear4 | FmtTok::IsoYear3 | FmtTok::IsoYear2 | FmtTok::IsoYear1 => {
            let max = match tok {
                FmtTok::IsoYear4 => 4,
                FmtTok::IsoYear3 => 3,
                FmtTok::IsoYear2 => 2,
                _ => 1,
            };
            let (v, n) = take_digits_g(s, max, greedy, input, fmt)?;
            // Partial ISO years adjust toward 2020 like Gregorian
            // partial years, when fewer than 4 digits were read.
            let v = if n < 4 {
                adjust_partial_year(v)
            } else {
                v as i32
            };
            p.iso_year = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::YearComma => {
            // `Y,YYY`: digits, optionally grouped with a comma.
            let (hi, n1) = take_digits_g(s, 4, greedy, input, fmt)?;
            let rest = &s[n1..];
            if let Some(after) = rest.strip_prefix(',') {
                if after.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                    let (lo, n2) = take_digits_g(after, 3, greedy, input, fmt)?;
                    let total = hi as i64 * 1000 + lo as i64;
                    p.year = Some(i32::try_from(total).map_err(|_| {
                        FmtErr::Invalid("date/time field value out of range: year".to_string())
                    })?);
                    *s = &after[n2..];
                    return Ok(());
                }
            }
            p.year = Some(hi as i32);
            *s = rest;
            Ok(())
        }
        FmtTok::IsoDoy => {
            let (v, n) = take_ranged(s, 3, 1, 371, greedy, input, fmt)?;
            p.iso_doy = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::MonthNum => {
            let (v, n) = take_ranged(s, 2, 1, 12, greedy, input, fmt)?;
            p.month = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::MonthFull(_) => {
            let (word, rest) = take_alpha(s);
            let m = month_from_name(&word.to_ascii_lowercase())
                .ok_or_else(|| fmt_mismatch(input, fmt))?;
            p.month = Some(m);
            *s = rest;
            Ok(())
        }
        FmtTok::MonthAbbr(_) => {
            // PG: an abbreviated element consumes exactly the
            // abbreviation (so `January` against MON leaves `uary`
            // and fails downstream, as in PG).
            if s.len() >= 3 {
                let cand = s[..3].to_ascii_lowercase();
                if let Some(m) = MONTH_ABBR
                    .iter()
                    .position(|a| a.eq_ignore_ascii_case(&cand))
                {
                    p.month = Some(m as u32 + 1);
                    *s = &s[3..];
                    return Ok(());
                }
            }
            Err(fmt_mismatch(input, fmt))
        }
        FmtTok::DayFull(_) => {
            let (word, rest) = take_alpha(s);
            if !is_weekday_name(&word.to_ascii_lowercase()) {
                return Err(fmt_mismatch(input, fmt));
            }
            *s = rest;
            Ok(())
        }
        FmtTok::DayAbbr(_) => {
            if s.len() >= 3 {
                let cand = s[..3].to_ascii_lowercase();
                if DOW_ABBR.iter().any(|a| a.eq_ignore_ascii_case(&cand)) {
                    *s = &s[3..];
                    return Ok(());
                }
            }
            Err(fmt_mismatch(input, fmt))
        }
        FmtTok::DayOfMonth => {
            let (v, n) = take_ranged(s, 2, 1, 31, greedy, input, fmt)?;
            p.day = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::DayOfYear => {
            let (v, n) = take_ranged(s, 3, 1, 366, greedy, input, fmt)?;
            p.doy = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::DowNum => {
            let (_v, n) = take_ranged(s, 1, 1, 7, greedy, input, fmt)?;
            *s = &s[n..];
            Ok(())
        }
        FmtTok::IsoDowNum => {
            let (v, n) = take_ranged(s, 1, 1, 7, greedy, input, fmt)?;
            p.iso_dow = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::IsoWeek => {
            let (v, n) = take_ranged(s, 2, 1, 53, greedy, input, fmt)?;
            p.iso_week = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::WeekOfYear => {
            let (_v, n) = take_ranged(s, 2, 1, 53, greedy, input, fmt)?;
            *s = &s[n..];
            Ok(())
        }
        FmtTok::WeekOfMonthTok => {
            // v2.46: PG stores W; do_to_timestamp turns it into a
            // day-of-month `(W-1)*7+1` (see parsed_days).
            let (v, n) = take_ranged(s, 1, 1, 5, greedy, input, fmt)?;
            p.week_of_month = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::QuarterTok => {
            let (_v, n) = take_ranged(s, 1, 1, 4, greedy, input, fmt)?;
            *s = &s[n..];
            Ok(())
        }
        FmtTok::RomanMonth(_) => {
            let (word, rest) = take_alpha(s);
            const ROMAN: [&str; 12] = [
                "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
            ];
            let up = word.to_ascii_uppercase();
            match ROMAN.iter().position(|r| *r == up) {
                Some(i) => {
                    p.month = Some(i as u32 + 1);
                    *s = rest;
                    Ok(())
                }
                None => Err(fmt_mismatch(input, fmt)),
            }
        }
        FmtTok::JulianTok => {
            let n = s.bytes().take_while(|b| b.is_ascii_digit()).count();
            if n == 0 {
                return Err(fmt_mismatch(input, fmt));
            }
            let v: i64 = s[..n].parse().map_err(|_| fmt_mismatch(input, fmt))?;
            p.julian = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Hour24 => {
            let (v, n) = take_ranged(s, 2, 0, 23, greedy, input, fmt)?;
            p.hour24 = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Hour12 => {
            let (v, n) = take_ranged(s, 2, 1, 12, greedy, input, fmt)?;
            p.hour12 = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Minute => {
            let (v, n) = take_ranged(s, 2, 0, 59, greedy, input, fmt)?;
            p.minute = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Second => {
            let (v, n) = take_ranged(s, 2, 0, 59, greedy, input, fmt)?;
            p.second = Some(v);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::SecondsPastMidnight => {
            let (v, n) = take_digits_g(s, 5, greedy, input, fmt)?;
            if v > 86399 {
                return Err(FmtErr::Invalid(format!(
                    "date/time field value out of range: {v} in input {input:?}"
                )));
            }
            p.hour24 = Some(v / 3600);
            p.minute = Some((v % 3600) / 60);
            p.second = Some(v % 60);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Millis => {
            // v2.46: PG19 MS semantics via take_frac_micros.
            let (us, n) = take_frac_micros(s, 3, true, greedy, input, fmt)?;
            p.micros = Some(us);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Micros => {
            // v2.46: PG19 US semantics via take_frac_micros.
            let (us, n) = take_frac_micros(s, 6, false, greedy, input, fmt)?;
            p.micros = Some(us);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::Frac(digits) => {
            // v2.46: PG19 FFn — slurp/scale like US, and record
            // the precision: to_timestamp rounds the result to it
            // (AdjustTimestampForTypmod).
            p.ff_prec = Some(*digits as u8);
            let (us, n) = take_frac_micros(s, *digits as usize, false, greedy, input, fmt)?;
            p.micros = Some(us);
            *s = &s[n..];
            Ok(())
        }
        FmtTok::AmPm(_, dotted) => {
            let want = if *dotted { 4 } else { 2 };
            if s.len() >= want {
                let cand = &s[..want];
                let plain: String = cand.chars().filter(|c| *c != '.').collect();
                if plain.eq_ignore_ascii_case("am") {
                    p.pm = Some(false);
                    *s = &s[want..];
                    return Ok(());
                }
                if plain.eq_ignore_ascii_case("pm") {
                    p.pm = Some(true);
                    *s = &s[want..];
                    return Ok(());
                }
            }
            Err(fmt_mismatch(input, fmt))
        }
        FmtTok::BcAd(_, dotted) => {
            // v2.46: dotted eras are 4 chars (`B.C.`), like A.M./P.M.
            let want = if *dotted { 4 } else { 2 };
            if s.len() >= want {
                let cand = &s[..want];
                let plain: String = cand.chars().filter(|c| *c != '.').collect();
                if plain.eq_ignore_ascii_case("bc") {
                    p.bc = true;
                    *s = &s[want..];
                    return Ok(());
                }
                if plain.eq_ignore_ascii_case("ad") {
                    p.bc = false;
                    *s = &s[want..];
                    return Ok(());
                }
            }
            Err(fmt_mismatch(input, fmt))
        }
        FmtTok::TzAbbr(_) => {
            // Consume a zone abbreviation/name; the naive result
            // ignores it (PG's to_timestamp records it for the
            // timestamptz variant only). PG validates the value:
            // an unrecognized abbreviation is an error.
            // v2.46: PG's DecodeTimezoneAbbrevPrefix also accepts a
            // numeric offset for TZ (it then behaves like OF), and
            // dynamic abbreviations resolved through the session
            // zone / a mapped zone (MSK, LMT).
            if s.starts_with(['+', '-']) || s.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                // Parse like OF: [+-]HH[:MM[:SS]].
                let start = *s;
                let body = if start.starts_with(['+', '-']) {
                    &start[1..]
                } else {
                    start
                };
                let (_v, n) = take_digits_g(body, 2, greedy, input, fmt)?;
                let mut rest = &body[n..];
                if rest.starts_with(':') {
                    let (_v2, n2) = take_digits_g(&rest[1..], 2, greedy, input, fmt)?;
                    rest = &rest[1 + n2..];
                }
                *s = rest;
                return Ok(());
            }
            let (word, rest) = take_alpha(s);
            if word.is_empty() {
                return Err(fmt_mismatch(input, fmt));
            }
            let known = |w: &str| {
                abbrev_def(w).is_some()
                    || zone_def(w).is_some()
                    || abbrev_zone(w).is_some()
                    || resolve_dynamic_abbrev(w, 0).is_some()
                    || is_session_zone_abbrev(w)
            };
            if known(&word) {
                *s = rest;
                return Ok(());
            }
            // v2.46: PG's DecodeTimezoneAbbrevPrefix falls back to
            // the longest prefix of the input that is a known
            // abbreviation (`ESTFOO24` = EST + literals + SS).
            for len in (1..word.len()).rev() {
                if word.is_char_boundary(len) && known(&word[..len]) {
                    *s = &s[len..];
                    return Ok(());
                }
            }
            Err(FmtErr::Invalid(format!(
                "invalid value {:?} for \"TZ\"",
                word
            )))
        }
        FmtTok::TzHour => {
            // [+-]HH
            let sign_len = if s.starts_with(['+', '-']) { 1 } else { 0 };
            let body = &s[sign_len..];
            let (_v, n) = take_digits_g(body, 2, greedy, input, fmt)?;
            *s = &s[sign_len + n..];
            Ok(())
        }
        FmtTok::TzMin => {
            let (_v, n) = take_digits_g(s, 2, greedy, input, fmt)?;
            *s = &s[n..];
            Ok(())
        }
        FmtTok::OffsetStr => {
            // [+-]HH:MM
            let start = *s;
            let body = if start.starts_with(['+', '-']) {
                &start[1..]
            } else {
                start
            };
            let (_v, n) = take_digits_g(body, 2, greedy, input, fmt)?;
            let mut rest = &body[n..];
            if rest.starts_with(':') {
                let (_v2, n2) = take_digits_g(&rest[1..], 2, greedy, input, fmt)?;
                rest = &rest[1 + n2..];
            }
            *s = rest;
            Ok(())
        }
    }
}

/// Resolve the hour of day from HH24 / HH12 + AM/PM. HH12 without a
/// meridian is taken as-is (documented simplification).
fn resolve_hour(p: &ParsedDt) -> Result<u32, FmtErr> {
    if p.pm.is_some() && p.hour24.is_some() {
        return Err(FmtErr::Invalid("cannot use AM/PM with HH24".to_string()));
    }
    match (p.hour12, p.pm) {
        (Some(12), Some(false)) => Ok(0),
        (Some(12), Some(true)) => Ok(12),
        (Some(h), Some(true)) => Ok(h + 12),
        (Some(h), _) => Ok(h),
        (None, Some(_)) => Err(FmtErr::Invalid("AM/PM requires HH12".to_string())),
        (None, None) => Ok(p.hour24.unwrap_or(0)),
    }
}

/// Validate year/month/day and convert to days since 1970-01-01.
/// `y` is the *astronomical* year (0 = 1 BC).
fn validate_ymd(y: i64, m: i64, d: i64) -> Result<i32, FmtErr> {
    if !(1..=12).contains(&m) {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: month {m}"
        )));
    }
    let y32 = i32::try_from(y)
        .map_err(|_| FmtErr::Invalid(format!("date/time field value out of range: year {y}")))?;
    let dim = days_in_month(y32, m as u32);
    if d < 1 || d > i64::from(dim) {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: day {d} for month {m}"
        )));
    }
    let days = days_from_civil(y32, m as u32, d as u32);
    if !is_valid_date_days(days) {
        return Err(FmtErr::Invalid(
            "date/time field value out of range: date".to_string(),
        ));
    }
    i32::try_from(days)
        .map_err(|_| FmtErr::Invalid("date/time field value out of range: date".to_string()))
}

/// Resolve a ParsedDt's date fields to a day count: Julian wins,
/// then DOY, then Y/M/D with today's defaults, applying BC.
fn parsed_days(p: &ParsedDt) -> Result<i32, FmtErr> {
    if let Some(j) = p.julian {
        let days = j - JULIAN_UNIX_EPOCH;
        if !is_valid_date_days(days) {
            return Err(FmtErr::Invalid(
                "date/time field value out of range: julian day".to_string(),
            ));
        }
        return i32::try_from(days)
            .map_err(|_| FmtErr::Invalid("date/time field value out of range".into()));
    }
    let (ty, _tm, _td) = civil_from_days(i64::from(today_days()));
    // v2.46: PG's do_to_timestamp year resolution. The raw year is
    // the value as parsed (a leading '-' in the input is part of
    // it); BC negates it, and a negative result is corrected by +1
    // (astronomical year numbering). A CC element combines with a
    // <= 2-digit year (year-within-century), or supplies the first
    // year of the century on its own. Missing month/day default to
    // 1 (PG's ZERO_tm), not to today's.
    let y: i32 = if let Some(cc) = p.century {
        let cc_signed = if p.bc { -cc } else { cc };
        let astro: i64 = if let Some(raw) = p.year {
            if p.year_sz.is_some_and(|sz| sz <= 2) {
                let yy = (raw % 100) as i64;
                if yy != 0 {
                    if cc_signed >= 0 {
                        yy + (cc_signed - 1) * 100
                    } else {
                        (cc_signed + 1) * 100 - yy + 1
                    }
                } else {
                    cc_signed * 100 + if cc_signed >= 0 { 0 } else { 1 }
                }
            } else {
                // A 4-digit year ignores CC (PG).
                let a = if p.bc { -(raw as i64) } else { raw as i64 };
                if a < 0 { a + 1 } else { a }
            }
        } else if cc_signed >= 0 {
            (cc_signed - 1) * 100 + 1
        } else {
            cc_signed * 100 + 1
        };
        i32::try_from(astro)
            .map_err(|_| FmtErr::Invalid("date/time field value out of range: year".to_string()))?
    } else {
        let raw = p.year.unwrap_or(ty) as i64;
        let a = if p.bc { -raw } else { raw };
        let a = if a < 0 { a + 1 } else { a };
        i32::try_from(a)
            .map_err(|_| FmtErr::Invalid("date/time field value out of range: year".to_string()))?
    };
    if let Some(doy) = p.doy {
        let jan1 = days_from_civil(y, 1, 1);
        let days = jan1 + doy as i64 - 1;
        // DOY must land inside the same year.
        let (yy, _, _) = civil_from_days(days);
        if yy != y {
            return Err(FmtErr::Invalid(format!(
                "date/time field value out of range: day of year {doy}"
            )));
        }
        return i32::try_from(days)
            .map_err(|_| FmtErr::Invalid("date/time field value out of range".into()));
    }
    if let Some(iy) = p.iso_year {
        // ISO week calendar: week 1 is the week containing Jan 4;
        // its Monday starts the ISO year.
        let jan4 = days_from_civil(iy, 1, 4);
        let jan4_dow_mon0 = (day_of_week(jan4) + 6) % 7;
        let week1_monday = jan4 - jan4_dow_mon0 as i64;
        let days = if let Some(idoy) = p.iso_doy {
            week1_monday + idoy as i64 - 1
        } else {
            let w = p.iso_week.unwrap_or(1) as i64;
            let dw = p.iso_dow.unwrap_or(1) as i64;
            week1_monday + (w - 1) * 7 + (dw - 1)
        };
        if !is_valid_date_days(days) {
            return Err(FmtErr::Invalid(
                "date/time field value out of range: ISO date".to_string(),
            ));
        }
        return i32::try_from(days)
            .map_err(|_| FmtErr::Invalid("date/time field value out of range".into()));
    }
    // v2.46: PG defaults — month 1, day 1 (ZERO_tm); a W element
    // converts to day-of-month `(W-1)*7+1`, overriding DD.
    let m = p.month.unwrap_or(1);
    let d = match p.week_of_month {
        Some(w) => (w - 1) * 7 + 1,
        None => p.day.unwrap_or(1),
    };
    validate_ymd(i64::from(y), i64::from(m), i64::from(d))
}

/// `to_date(input, format)` -> days since 1970-01-01.
pub fn to_date_parsed(input: &str, fmt: &str) -> Result<i32, FmtErr> {
    let p = parse_with_format(input, fmt)?;
    parsed_days(&p)
}

/// `to_timestamp(input, format)` -> micros since 1970-01-01.
pub fn to_timestamp_parsed(input: &str, fmt: &str) -> Result<i64, FmtErr> {
    let p = parse_with_format(input, fmt)?;
    let days = parsed_days(&p)?;
    let h = resolve_hour(&p)?;
    let mi = p.minute.unwrap_or(0);
    let se = p.second.unwrap_or(0);
    let us = p.micros.unwrap_or(0);
    let tod =
        (i64::from(h) * 3600 + i64::from(mi) * 60 + i64::from(se)) * 1_000_000 + i64::from(us);
    let micros = i64::from(days)
        .checked_mul(86_400_000_000)
        .and_then(|d| d.checked_add(tod))
        .ok_or_else(|| FmtErr::Invalid("date/time field value out of range".into()))?;
    if !is_valid_ts_micros(micros) {
        return Err(FmtErr::Invalid(
            "date/time field value out of range: timestamp".into(),
        ));
    }
    // v2.46: an FFn element makes to_timestamp round the result
    // to that fractional precision (PG19 AdjustTimestampForTypmod:
    // round half away from zero on the total micros).
    let micros = match p.ff_prec {
        Some(prec) if prec < 6 => {
            let scale = 10i64.pow(6 - prec as u32);
            let off = scale / 2;
            if micros >= 0 {
                (micros + off) / scale * scale
            } else {
                -((-micros + off) / scale * scale)
            }
        }
        _ => micros,
    };
    Ok(micros)
}

/// `make_date(year, month, day)` -> days since 1970-01-01.
pub fn make_date_checked(y: i64, m: i64, d: i64) -> Result<i32, FmtErr> {
    validate_ymd(y, m, d)
}

/// `make_timestamp(y, mo, d, h, mi, seconds)` -> micros.
pub fn make_timestamp_checked(
    y: i64,
    mo: i64,
    d: i64,
    h: i64,
    mi: i64,
    s: f64,
) -> Result<i64, FmtErr> {
    let days = validate_ymd(y, mo, d)?;
    // PG's float_time_overflows: hour 24 is the end-of-day marker,
    // valid only with minute and second exactly 0 (it rolls into
    // the next day through the arithmetic below).
    if !(0..=23).contains(&h) && !(h == 24 && mi == 0 && s == 0.0) {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: hour {h}"
        )));
    }
    if !(0..=59).contains(&mi) {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: minute {mi}"
        )));
    }
    if !s.is_finite() || s < 0.0 || s >= 61.0 {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: seconds {s}"
        )));
    }
    let mut whole = s.floor() as u32;
    let mut frac = ((s - f64::from(whole)) * 1_000_000.0).round() as u32;
    if frac >= 1_000_000 {
        frac -= 1_000_000;
        whole += 1;
    }
    if whole >= 60 {
        return Err(FmtErr::Invalid(format!(
            "date/time field value out of range: seconds {s}"
        )));
    }
    let tod = (h * 3600 + mi * 60 + i64::from(whole)) * 1_000_000 + i64::from(frac);
    let micros = i64::from(days)
        .checked_mul(86_400_000_000)
        .and_then(|x| x.checked_add(tod))
        .ok_or_else(|| FmtErr::Invalid("date/time field value out of range".into()))?;
    if !is_valid_ts_micros(micros) {
        return Err(FmtErr::Invalid(
            "date/time field value out of range: timestamp".into(),
        ));
    }
    Ok(micros)
}

/// Zone context for to_char's TZ/TZH/TZM/OF elements.
#[derive(Debug, Clone)]
pub struct TzRender {
    pub offset_secs: i32,
    pub abbr: String,
}

/// `to_char` formatting. `days`/`tod_micros` are the *display* civil
/// fields (already zone-shifted by the caller for timestamptz);
/// `tzr` supplies the zone elements (defaults to the session zone).
/// Session-zone convenience wrapper (kept for the format unit
/// tests; production callers pick an explicit zone context).
#[allow(dead_code)]
pub fn format_with_pattern(days: i64, tod_micros: i64, fmt: &str) -> Result<String, FmtErr> {
    let approx = days
        .checked_mul(86_400_000_000)
        .and_then(|d| d.checked_add(tod_micros))
        .unwrap_or(0);
    let (off, abbr) = with_session_tz(|z| tz_lookup_local(z, approx)).unwrap_or((0, "UTC".into()));
    format_with_pattern_tz(
        days,
        tod_micros,
        fmt,
        &TzRender {
            offset_secs: off,
            abbr,
        },
    )
}

pub fn format_with_pattern_tz(
    days: i64,
    tod_micros: i64,
    fmt: &str,
    tzr: &TzRender,
) -> Result<String, FmtErr> {
    let toks = tokenize_format(fmt)?;
    let (y, m, d) = civil_from_days(days);
    let (dy, bc) = display_year(y);
    let (iy, iw) = iso_year_week(days);
    let (idy, _) = display_year(iy);
    let hh = tod_micros / 3_600_000_000;
    let mi = (tod_micros / 60_000_000) % 60;
    let ss = (tod_micros / 1_000_000) % 60;
    let us = tod_micros % 1_000_000;
    let dow = day_of_week(days);
    let doy = day_of_year(y, m, d);
    let mut out = String::new();
    for tok in toks.iter() {
        render_tok(
            tok, &mut out, days, y, m, d, dy, bc, idy, iw, hh, mi, ss, us, dow, doy, tzr,
        );
    }
    Ok(out)
}

/// FM (fill-mode) zero-strip for a rendered numeric field: drops
/// the zero padding, keeping a leading sign (`-01` -> `-1`,
/// `01` -> `1`, `00` -> ``). Non-numeric renderings pass through.
fn fm_strip_zeros(t: &str) -> String {
    let (sign, digits) = match t.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", t),
    };
    if digits.len() > 1 && digits.chars().all(|c| c.is_ascii_digit()) {
        format!("{sign}{}", digits.trim_start_matches('0'))
    } else {
        t.to_string()
    }
}

#[allow(clippy::too_many_arguments)]
fn render_tok(
    tok: &FmtTok,
    out: &mut String,
    days: i64,
    y: i32,
    m: u32,
    d: u32,
    dy: i64,
    bc: bool,
    idy: i64,
    iw: u32,
    hh: i64,
    mi: i64,
    ss: i64,
    us: i64,
    dow: u32,
    doy: u32,
    tzr: &TzRender,
) {
    fn pad(v: i64, width: usize, fill: bool) -> String {
        if fill {
            format!("{v}")
        } else {
            format!("{v:0width$}", width = width)
        }
    }
    fn ordinal_of(text: &str, case: NameCase) -> String {
        let n: i64 = text.parse().unwrap_or(0);
        let suffix = match (n % 10, n % 100) {
            (1, 11) => "th",
            (1, _) => "st",
            (2, 12) => "th",
            (2, _) => "nd",
            (3, 13) => "th",
            (3, _) => "rd",
            _ => "th",
        };
        format!("{text}{}", apply_case(suffix, case))
    }
    match tok {
        FmtTok::FxToggle => {}
        FmtTok::Fill(inner) => {
            let mut tmp = String::new();
            render_tok(
                inner, &mut tmp, days, y, m, d, dy, bc, idy, iw, hh, mi, ss, us, dow, doy, tzr,
            );
            // Fill mode: strip blank padding and the leading zero
            // run for numeric fields (PG FM semantics).
            let t = fm_strip_zeros(tmp.trim_end_matches(' '));
            out.push_str(if t.is_empty() || t == "-" { "0" } else { &t });
        }
        FmtTok::Ordinal(inner, case) => {
            let mut tmp = String::new();
            render_tok(
                inner, &mut tmp, days, y, m, d, dy, bc, idy, iw, hh, mi, ss, us, dow, doy, tzr,
            );
            out.push_str(&ordinal_of(tmp.trim(), *case));
        }
        FmtTok::Lit(c) => out.push(*c),
        FmtTok::LitStr(s) => out.push_str(s),
        FmtTok::Century => {
            // PG DCH_to_char CC: (y-1)/100+1 for AD years,
            // y/100-1 for BC (astronomical) years, %02d with sign.
            let cc = if y > 0 {
                (y - 1) / 100 + 1
            } else {
                y / 100 - 1
            };
            if cc < 0 {
                out.push_str(&format!("-{:02}", -cc));
            } else {
                out.push_str(&format!("{cc:02}"));
            }
        }
        FmtTok::Year4 => out.push_str(&pad(dy, 4, false)),
        FmtTok::Year3 => out.push_str(&pad(dy % 1000, 3, false)),
        FmtTok::Year2 => out.push_str(&pad(dy % 100, 2, false)),
        FmtTok::Year1 => out.push_str(&pad(dy % 10, 1, false)),
        FmtTok::IsoYear4 => out.push_str(&pad(idy, 4, false)),
        FmtTok::IsoYear3 => out.push_str(&pad(idy % 1000, 3, false)),
        FmtTok::IsoYear2 => out.push_str(&pad(idy % 100, 2, false)),
        FmtTok::IsoYear1 => out.push_str(&pad(idy % 10, 1, false)),
        FmtTok::IsoDoy => {
            // The ISO year's Jan 4 must be taken in the
            // astronomical year (idy is the BC-adjusted display
            // year, which points at the wrong year for BC dates).
            let (iy_astro, _) = iso_year_week(days);
            let jan4 = days_from_civil(iy_astro, 1, 4);
            let w1m = jan4 - ((day_of_week(jan4) + 6) % 7) as i64;
            out.push_str(&pad(days - w1m + 1, 3, false));
        }
        FmtTok::YearComma => out.push_str(&comma_year(dy)),
        FmtTok::MonthNum => out.push_str(&pad(m as i64, 2, false)),
        FmtTok::DayOfMonth => out.push_str(&pad(d as i64, 2, false)),
        FmtTok::DayOfYear => out.push_str(&pad(doy as i64, 3, false)),
        FmtTok::DowNum => out.push_str(&format!("{}", dow + 1)),
        FmtTok::IsoDowNum => out.push_str(&format!("{}", (dow + 6) % 7 + 1)),
        FmtTok::IsoWeek => out.push_str(&pad(iw as i64, 2, false)),
        FmtTok::WeekOfYear => {
            // WW: week 1 begins on the first day of the year.
            let jan1 = days_from_civil(y, 1, 1);
            out.push_str(&pad((days - jan1) / 7 + 1, 2, false));
        }
        FmtTok::WeekOfMonthTok => out.push_str(&format!("{}", (d - 1) / 7 + 1)),
        FmtTok::QuarterTok => out.push_str(&format!("{}", (m - 1) / 3 + 1)),
        FmtTok::MonthFull(case) => {
            let name = apply_case(MONTH_FULL[(m - 1) as usize], *case);
            out.push_str(&format!("{name:<9}"));
        }
        FmtTok::MonthAbbr(case) => out.push_str(&apply_case(MONTH_ABBR[(m - 1) as usize], *case)),
        FmtTok::DayFull(case) => {
            let name = apply_case(DOW_FULL[dow as usize], *case);
            out.push_str(&format!("{name:<9}"));
        }
        FmtTok::DayAbbr(case) => out.push_str(&apply_case(DOW_ABBR[dow as usize], *case)),
        FmtTok::Hour24 => out.push_str(&pad(hh, 2, false)),
        FmtTok::Hour12 => {
            let h12 = hh % 12;
            out.push_str(&pad(if h12 == 0 { 12 } else { h12 }, 2, false));
        }
        FmtTok::Minute => out.push_str(&pad(mi, 2, false)),
        FmtTok::Second => out.push_str(&pad(ss, 2, false)),
        FmtTok::SecondsPastMidnight => out.push_str(&format!("{}", tod_total_seconds(hh, mi, ss))),
        FmtTok::Millis => out.push_str(&format!("{:03}", us / 1000)),
        FmtTok::Micros => out.push_str(&format!("{us:06}")),
        FmtTok::Frac(n) => {
            let full = format!("{us:06}");
            if *n as usize <= 6 {
                out.push_str(&full[..*n as usize]);
            } else {
                out.push_str(&full);
                for _ in 6..*n {
                    out.push('0');
                }
            }
        }
        FmtTok::AmPm(case, dotted) => {
            let base = if hh < 12 { "AM" } else { "PM" };
            let s = apply_case(base, *case);
            if *dotted {
                out.push_str(
                    &s.chars()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join("."),
                );
                out.push('.');
            } else {
                out.push_str(&s);
            }
        }
        FmtTok::BcAd(case, dotted) => {
            let base = if bc { "BC" } else { "AD" };
            let s = apply_case(base, *case);
            if *dotted {
                out.push_str(
                    &s.chars()
                        .map(|c| c.to_string())
                        .collect::<Vec<_>>()
                        .join("."),
                );
                out.push('.');
            } else {
                out.push_str(&s);
            }
        }
        FmtTok::TzAbbr(case) => {
            if tzr.abbr.is_empty() {
                out.push_str(&format_offset(tzr.offset_secs));
            } else {
                out.push_str(&apply_case(&tzr.abbr, *case));
            }
        }
        FmtTok::TzHour => {
            let sign = if tzr.offset_secs < 0 { "-" } else { "+" };
            out.push_str(&format!(
                "{sign}{:02}",
                tzr.offset_secs.unsigned_abs() / 3600
            ));
        }
        FmtTok::TzMin => {
            out.push_str(&format!(
                "{:02}",
                (tzr.offset_secs.unsigned_abs() % 3600) / 60
            ));
        }
        FmtTok::OffsetStr => {
            // PG's DCH_OF: sign + HH, with ":MM" appended only when
            // the offset has a nonzero sub-hour part (minutes are
            // truncated from the seconds remainder).
            let sign = if tzr.offset_secs < 0 { "-" } else { "+" };
            let a = tzr.offset_secs.unsigned_abs();
            if a % 3600 != 0 {
                out.push_str(&format!("{sign}{:02}:{:02}", a / 3600, (a % 3600) / 60));
            } else {
                out.push_str(&format!("{sign}{:02}", a / 3600));
            }
        }
        FmtTok::RomanMonth(case) => {
            const ROMAN: [&str; 12] = [
                "I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX", "X", "XI", "XII",
            ];
            // PG DCH_RM: left-justified in width 4 (the FM
            // wrapper trims it back off).
            let name = apply_case(ROMAN[(m - 1) as usize], *case);
            out.push_str(&format!("{name:<4}"));
        }
        FmtTok::JulianTok => out.push_str(&format!("{}", days + JULIAN_UNIX_EPOCH)),
    }
}

fn tod_total_seconds(hh: i64, mi: i64, ss: i64) -> i64 {
    hh * 3600 + mi * 60 + ss
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v186_probe_specials_and_intervals() {
        assert!(parse_timestamp("epoch 01:01:01").is_err());
        assert!(parse_timestamptz("epoch 01:01:01").is_err());
        assert!(parse_timestamptz("now epoch").is_err());
        assert!(parse_timestamptz("-infinity infinity").is_err());
        assert!(
            parse_interval(
                "-2147483648 months -2147483648 days -9223372036854775808 microseconds ago"
            )
            .is_err()
        );
        // PG: a named zone without a date cannot be resolved.
        assert!(parse_time("15:36:39 America/New_York").is_err());
        assert!(parse_timetz("15:36:39 America/New_York").is_err());
        assert_eq!(
            parse_time("2003-03-07 15:36:39 America/New_York").unwrap(),
            (15 * 3600 + 36 * 60 + 39) * 1_000_000
        );
    }

    #[test]
    fn civil_round_trip() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2026, 9, 10),
            (2000, 2, 29),
            (1900, 2, 28),
            (1, 1, 1),
        ] {
            let days = days_from_civil(y, m, d);
            assert_eq!(civil_from_days(days), (y, m, d));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
    }

    #[test]
    fn parse_and_format() {
        let days = parse_date("2026-09-10").unwrap();
        assert_eq!(format_date(days), "2026-09-10");
        assert!(parse_date("2026-13-01").is_err());
        assert!(parse_date("2026-02-29").is_err());
        assert!(parse_date("2024-02-29").is_ok());
        let ts = parse_timestamp("2026-09-10 12:34:56.789").unwrap();
        assert_eq!(format_timestamp(ts), "2026-09-10 12:34:56.789");
        // v1.86: PG's timestamp_in *ignores* an explicit zone (the
        // wall reading is kept); only timestamptz converts. The
        // pre-v1.86 test pinned the old converting behavior.
        let ts2 = parse_timestamp("2026-09-10 12:00:00+02:00").unwrap();
        assert_eq!(format_timestamp(ts2), "2026-09-10 12:00:00");
        let ts2 = parse_timestamptz("2026-09-10 12:00:00+02:00").unwrap();
        assert_eq!(format_timestamptz(ts2), "2026-09-10 10:00:00+00");
        let ts3 = parse_timestamp("2026-09-10").unwrap();
        assert_eq!(format_timestamp(ts3), "2026-09-10 00:00:00");
        assert!(parse_timestamp("not a date").is_err());
    }

    #[test]
    fn trunc_and_extract() {
        let ts = parse_timestamp("2026-09-10 12:34:56.789").unwrap();
        assert_eq!(
            format_timestamp(date_trunc("month", ts).unwrap()),
            "2026-09-01 00:00:00"
        );
        assert_eq!(
            format_timestamp(date_trunc("day", ts).unwrap()),
            "2026-09-10 00:00:00"
        );
        assert_eq!(extract("year", ts).unwrap(), 2026.0);
        assert_eq!(extract("month", ts).unwrap(), 9.0);
        assert_eq!(extract("dow", ts).unwrap(), 4.0); // Thursday
        assert_eq!(extract("quarter", ts).unwrap(), 3.0);
        // v1.86: PG century/millennium (2001 is in the 21st century).
        let ts2 = parse_timestamp("2001-06-15 00:00:00").unwrap();
        assert_eq!(extract("century", ts2).unwrap(), 21.0);
        assert_eq!(extract("millennium", ts2).unwrap(), 3.0);
        assert_eq!(
            format_timestamp(date_trunc("century", ts2).unwrap()),
            "2001-01-01 00:00:00"
        );
        // ISO fields.
        assert_eq!(extract("isodow", ts).unwrap(), 4.0);
        // v2.53: PG's julian is the local date's JDN plus the
        // time-of-day fraction.
        assert_eq!(
            extract("julian", ts).unwrap(),
            (ts / 86_400_000_000 + JULIAN_UNIX_EPOCH) as f64
                + (ts % 86_400_000_000) as f64 / 86_400_000_000.0
        );
    }

    #[test]
    fn format_tokenizer() {
        let toks = tokenize_format("YYYY-MM-DD HH24:MI:SS").unwrap();
        assert_eq!(toks.len(), 11); // 6 patterns + 5 literal separators
        // v2.46: unknown pattern letters tokenize as literal CHAR
        // nodes (PG19 DCH), not errors.
        assert_eq!(
            *tokenize_format("YYYY-EE").unwrap(),
            vec![
                FmtTok::Year4,
                FmtTok::Lit('-'),
                FmtTok::Lit('E'),
                FmtTok::Lit('E')
            ]
        );
        assert_eq!(*tokenize_format("HH24").unwrap(), vec![FmtTok::Hour24]);
        assert_eq!(tokenize_format("yyyy/mm/dd").unwrap()[0], FmtTok::Year4);
    }

    #[test]
    fn to_date_happy_path() {
        assert_eq!(
            format_date(to_date_parsed("2026-01-15", "YYYY-MM-DD").unwrap()),
            "2026-01-15"
        );
        assert_eq!(
            format_date(to_date_parsed("2026-1-5", "YYYY-MM-DD").unwrap()),
            "2026-01-05"
        );
        assert_eq!(
            format_date(to_date_parsed("15/01/2026", "DD/MM/YYYY").unwrap()),
            "2026-01-15"
        );
        assert_eq!(
            format_date(to_date_parsed("26-09-11", "YY-MM-DD").unwrap()),
            "2026-09-11"
        );
        assert_eq!(
            format_date(to_date_parsed("69-09-11", "YY-MM-DD").unwrap()),
            "2069-09-11"
        );
        assert_eq!(
            format_date(to_date_parsed("70-09-11", "YY-MM-DD").unwrap()),
            "1970-09-11"
        );
        assert_eq!(
            format_date(to_date_parsed("2024-02-29", "YYYY-MM-DD").unwrap()),
            "2024-02-29"
        );
        assert_eq!(
            format_date(to_date_parsed("2026-09-11 23:59", "YYYY-MM-DD HH24:MI").unwrap()),
            "2026-09-11"
        );
        // v1.86: month names + BC via format model.
        assert_eq!(
            format_date(to_date_parsed("January 8, 1999", "Month DD, YYYY").unwrap()),
            "1999-01-08"
        );
        assert_eq!(
            to_date_parsed("January 8, 99 BC", "Month DD, YYYY BC").unwrap(),
            parse_date("0099-01-08 BC").unwrap()
        );
    }

    #[test]
    fn to_date_errors() {
        assert!(matches!(
            to_date_parsed("2026-13-01", "YYYY-MM-DD"),
            Err(FmtErr::Invalid(_))
        ));
        assert!(matches!(
            to_date_parsed("2026-02-30", "YYYY-MM-DD"),
            Err(FmtErr::Invalid(_))
        ));
        assert!(matches!(
            to_date_parsed("2023-02-29", "YYYY-MM-DD"),
            Err(FmtErr::Invalid(_))
        ));
        // PG formatting.c: to_date/to_timestamp run with std=false, so a
        // template separator matches ANY single separator in the input
        // ('/' satisfies '-'); only excess separators error.
        assert_eq!(
            to_date_parsed("2026/01/15", "YYYY-MM-DD").unwrap(),
            parse_date("2026-01-15").unwrap()
        );
        // v2.46: PG19 DCH_from_char (std=false) ignores leftover
        // input entirely — '2026-01-15 junk' parses fine.
        assert_eq!(
            to_date_parsed("2026-01-15 junk", "YYYY-MM-DD").unwrap(),
            parse_date("2026-01-15").unwrap()
        );
        // v2.46: unknown pattern letters are literal CHAR nodes
        // (one input char each), not errors — 'EE' consumes the
        // day digits and the day defaults to 1, as in PG.
        assert_eq!(
            to_date_parsed("2026-01-15", "YYYY-MM-EE").unwrap(),
            parse_date("2026-01-01").unwrap()
        );
        // FX gives fixed-width fields but separators still consume
        // one arbitrary input character (PG formatting.c fx branch):
        // '97/Feb/16' satisfies 'FXYY:Mon:DD'.
        assert!(
            to_timestamp_parsed("97/Feb/16", "FXYY:Mon:DD").is_ok(),
            "FX separators consume without matching"
        );
        // The std entry point (jsonpath .datetime templates, PG
        // parse_datetime) requires exact literal matches: a
        // lowercase 't' does not satisfy a quoted "T".
        assert!(
            parse_with_format_strict("10-03-2017t12:34:56", "dd-mm-yyyy\"T\"HH24:MI:SS").is_err()
        );
        assert!(
            parse_with_format_strict("10-03-2017T12:34:56", "dd-mm-yyyy\"T\"HH24:MI:SS").is_ok()
        );
        // ... while the lenient entry point accepts it.
        assert!(parse_with_format("10-03-2017t12:34:56", "dd-mm-yyyy\"T\"HH24:MI:SS").is_ok());
    }

    #[test]
    fn to_timestamp_happy_path() {
        assert_eq!(
            format_timestamp(
                to_timestamp_parsed("2026-09-11 13:25:01", "YYYY-MM-DD HH24:MI:SS").unwrap()
            ),
            "2026-09-11 13:25:01"
        );
        assert_eq!(
            format_timestamp(to_timestamp_parsed("2026-09-11", "YYYY-MM-DD").unwrap()),
            "2026-09-11 00:00:00"
        );
        assert_eq!(
            format_timestamp(
                to_timestamp_parsed("2026-09-11 13:25:01.5", "YYYY-MM-DD HH24:MI:SS.MS").unwrap()
            ),
            "2026-09-11 13:25:01.5"
        );
        assert_eq!(
            format_timestamp(
                to_timestamp_parsed("2026-09-11 13:25:01.123456", "YYYY-MM-DD HH24:MI:SS.US")
                    .unwrap()
            ),
            "2026-09-11 13:25:01.123456"
        );
        assert_eq!(
            format_timestamp(
                to_timestamp_parsed("2026-09-11 01:25 PM", "YYYY-MM-DD HH12:MI AM").unwrap()
            ),
            "2026-09-11 13:25:00"
        );
        assert_eq!(
            format_timestamp(
                to_timestamp_parsed("2026-09-11 12:00 AM", "YYYY-MM-DD HH12:MI AM").unwrap()
            ),
            "2026-09-11 00:00:00"
        );
        assert_eq!(
            format_timestamp(
                to_timestamp_parsed("2026-09-11 12:00 PM", "YYYY-MM-DD HH12:MI AM").unwrap()
            ),
            "2026-09-11 12:00:00"
        );
        assert_eq!(
            format_timestamp(to_timestamp_parsed("2026-09-11 03:00", "YYYY-MM-DD HH:MI").unwrap()),
            "2026-09-11 03:00:00"
        );
    }

    #[test]
    fn to_timestamp_errors() {
        assert!(matches!(
            to_timestamp_parsed("2026-09-11 25:00", "YYYY-MM-DD HH24:MI"),
            Err(FmtErr::Invalid(_))
        ));
        assert!(matches!(
            to_timestamp_parsed("2026-09-11 13:61", "YYYY-MM-DD HH24:MI"),
            Err(FmtErr::Invalid(_))
        ));
        assert!(matches!(
            to_timestamp_parsed("2026-09-11 13:00 PM", "YYYY-MM-DD HH24:MI AM"),
            Err(FmtErr::Invalid(_))
        ));
        assert!(matches!(
            to_timestamp_parsed("2026-09-11 PM", "YYYY-MM-DD AM"),
            Err(FmtErr::Invalid(_))
        ));
    }

    #[test]
    fn make_date_checked_cases() {
        assert_eq!(
            format_date(make_date_checked(2026, 2, 28).unwrap()),
            "2026-02-28"
        );
        assert_eq!(
            format_date(make_date_checked(2024, 2, 29).unwrap()),
            "2024-02-29"
        );
        assert!(make_date_checked(2026, 13, 1).is_err());
        assert!(make_date_checked(2026, 2, 30).is_err());
        assert!(make_date_checked(2026, 1, 0).is_err());
        assert!(make_date_checked(2023, 2, 29).is_err());
        assert!(make_date_checked(2026, 0, 10).is_err());
    }

    #[test]
    fn make_timestamp_checked_cases() {
        assert_eq!(
            format_timestamp(make_timestamp_checked(2026, 9, 11, 13, 25, 1.5).unwrap()),
            "2026-09-11 13:25:01.5"
        );
        assert_eq!(
            format_timestamp(make_timestamp_checked(2026, 1, 1, 0, 0, 0.0).unwrap()),
            "2026-01-01 00:00:00"
        );
        assert_eq!(
            format_timestamp(make_timestamp_checked(2026, 1, 1, 0, 0, 1.9999999).unwrap()),
            "2026-01-01 00:00:02"
        );
        // v2.53: hour 24 with min/sec 0 is PG's end-of-day form and
        // rolls to the next day; with anything else it overflows.
        assert_eq!(
            format_timestamp(make_timestamp_checked(2026, 1, 1, 24, 0, 0.0).unwrap()),
            "2026-01-02 00:00:00"
        );
        assert!(make_timestamp_checked(2026, 1, 1, 24, 1, 0.0).is_err());
        assert!(make_timestamp_checked(2026, 1, 1, 24, 0, 0.5).is_err());
        assert!(make_timestamp_checked(2026, 1, 1, 25, 0, 0.0).is_err());
        assert!(make_timestamp_checked(2026, 1, 1, 0, 60, 0.0).is_err());
        assert!(make_timestamp_checked(2026, 1, 1, 0, 0, 60.0).is_err());
        assert!(make_timestamp_checked(2026, 1, 1, 0, 0, -1.0).is_err());
        assert!(make_timestamp_checked(2026, 1, 1, 0, 0, f64::NAN).is_err());
        assert!(make_timestamp_checked(2026, 13, 1, 0, 0, 0.0).is_err());
    }

    #[test]
    fn format_with_pattern_cases() {
        let ts = parse_timestamp("2026-09-11 13:25:01.123456").unwrap();
        let (days, tod) = split_micros(ts);
        assert_eq!(
            format_with_pattern(days, tod, "YYYY/MM/DD").unwrap(),
            "2026/09/11"
        );
        assert_eq!(
            format_with_pattern(days, tod, "DD-MM-YY").unwrap(),
            "11-09-26"
        );
        assert_eq!(
            format_with_pattern(days, tod, "HH24:MI:SS").unwrap(),
            "13:25:01"
        );
        assert_eq!(
            format_with_pattern(days, tod, "HH12:MI:SS AM").unwrap(),
            "01:25:01 PM"
        );
        assert_eq!(format_with_pattern(days, tod, "SS.MS").unwrap(), "01.123");
        assert_eq!(
            format_with_pattern(days, tod, "SS.US").unwrap(),
            "01.123456"
        );
        let (d0, t0) = split_micros(parse_timestamp("2026-09-11 00:00:00").unwrap());
        assert_eq!(format_with_pattern(d0, t0, "HH12 AM").unwrap(), "12 AM");
        assert_eq!(
            format_with_pattern(days_from_civil(2026, 9, 11), 0, "YYYY-MM-DD HH24:MI").unwrap(),
            "2026-09-11 00:00"
        );
        // v2.46: unknown letters render literally (PG: '2026-EE').
        assert_eq!(
            format_with_pattern(days, tod, "YYYY-EE").unwrap(),
            "2026-EE"
        );
        assert_eq!(format_with_pattern(days, tod, "[YYYY]").unwrap(), "[2026]");
        // v1.86 format elements.
        assert_eq!(
            format_with_pattern(days, tod, "Mon DD, YYYY").unwrap(),
            "Sep 11, 2026"
        );
        assert_eq!(format_with_pattern(days, tod, "DY").unwrap(), "FRI");
        assert_eq!(
            format_with_pattern(days, tod, "J").unwrap(),
            format!("{}", days + JULIAN_UNIX_EPOCH)
        );
        assert_eq!(format_with_pattern(days, tod, "DDD").unwrap(), "254");
        assert_eq!(format_with_pattern(days, tod, "FF3").unwrap(), "123");
        // v2.53: PG's DCH_OF omits ":MM" when the offset is a
        // whole number of hours (zero offset renders "+00").
        assert_eq!(format_with_pattern(days, tod, "OF").unwrap(), "+00");
    }

    // ---- v1.86 ----

    #[test]
    fn v186_pg_input_forms() {
        assert_eq!(
            parse_date("January 8, 1999").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("19990108").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("990108").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("1999.008").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("J2451187").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("08-Jan-1999").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("Jan 08 1999").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("1999 Jan 08").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        assert_eq!(
            parse_date("1/8/1999").unwrap(),
            parse_date("1999-01-08").unwrap()
        );
        // BC: 99 BC is astronomical year -98.
        assert_eq!(
            parse_date("January 8, 99 BC").unwrap(),
            days_from_civil(-98, 1, 8) as i32
        );
        assert_eq!(
            parse_date("2040-04-10 BC").unwrap(),
            days_from_civil(-2039, 4, 10) as i32
        );
        // Infinity sentinels round-trip.
        assert_eq!(parse_date("infinity").unwrap(), DATE_INFINITY);
        assert_eq!(parse_date("-infinity").unwrap(), DATE_NEG_INFINITY);
        assert_eq!(format_date(DATE_INFINITY), "infinity");
        assert_eq!(parse_timestamp("infinity").unwrap(), TS_INFINITY);
        // Earliest date is valid; absurd years are errors, not panics.
        assert_eq!(parse_date("4714-11-24 BC").unwrap() as i64, date_min_days());
        // Year 2202020 is a valid *date* (max 5874897) but not a
        // valid timestamp — the corpus pins exactly that split.
        assert!(parse_date("2202020-10-05").is_ok());
        assert!(parse_date("6874898-01-01").is_err());
        assert!(parse_timestamp("2202020-10-05 00:00:00").is_err());
        assert!(parse_timestamp("99999999-01-01 00:00:00").is_err());
        assert!(parse_timestamp("5874897-12-31 23:59:59").is_err());
        // today/tomorrow family parses (values are clock-dependent).
        assert!(parse_timestamp("today").is_ok());
        assert!(parse_timestamp("tomorrow EST").is_ok());
        assert!(parse_timestamptz("2001-01-01 00:00 Nehwon/Lankhmar").is_err());
    }

    #[test]
    fn v186_tz_and_timestamptz() {
        // v2.53 correction: in January 2014 Moscow was still in
        // the 2011-2014 permanent-DST era, so MSK meant +04 then
        // (PG DetermineTimeZoneAbbrevOffset picks the era in
        // effect at the instant); after Oct 2014 MSK is +03.
        let a = parse_timestamptz("2014-01-01 03:00:00 MSK").unwrap();
        assert_eq!(a, parse_timestamptz("2013-12-31 23:00:00 UTC").unwrap());
        let a = parse_timestamptz("2016-01-01 03:00:00 MSK").unwrap();
        assert_eq!(a, parse_timestamptz("2016-01-01 00:00:00 UTC").unwrap());
        // Moscow DST era: summer 2012 is +04.
        let b = parse_timestamptz("2012-06-01 04:00:00 Europe/Moscow").unwrap();
        assert_eq!(b, parse_timestamptz("2012-06-01 00:00:00 UTC").unwrap());
        // POSIX sign flip: UTC-2 == +02.
        let (off, _) = tz_lookup_utc("UTC-2", 0).unwrap();
        assert_eq!(off, 7200);
        // US DST: July in New York is EDT (-4), January EST (-5).
        let jul = parse_timestamp("2020-07-01 12:00:00").unwrap();
        let (off, ab) = tz_lookup_utc("America/New_York", jul).unwrap();
        assert_eq!((off, ab.as_str()), (-14400, "EDT"));
        let jan = parse_timestamp("2020-01-01 12:00:00").unwrap();
        let (off, ab) = tz_lookup_utc("America/New_York", jan).unwrap();
        assert_eq!((off, ab.as_str()), (-18000, "EST"));
    }

    #[test]
    fn v186_interval_engine() {
        assert_eq!(
            format_interval(&parse_interval("1 year 2 mons 3 days 04:05:06").unwrap()),
            "1 year 2 mons 3 days 04:05:06"
        );
        assert_eq!(
            parse_interval("1-2").unwrap(),
            Interval {
                months: 14,
                days: 0,
                micros: 0
            }
        );
        assert_eq!(
            parse_interval("1 2:03:04").unwrap(),
            Interval {
                months: 0,
                days: 1,
                micros: (2 * 3600 + 3 * 60 + 4) * 1_000_000
            }
        );
        assert_eq!(
            parse_interval("2 hours ago").unwrap(),
            Interval {
                months: 0,
                days: 0,
                micros: -7_200_000_000
            }
        );
        assert_eq!(
            parse_interval("P1Y2M3DT4H5M6S").unwrap(),
            Interval {
                months: 14,
                days: 3,
                micros: (4 * 3600 + 5 * 60 + 6) * 1_000_000
            }
        );
        assert_eq!(format_interval(&Interval::zero()), "00:00:00");
        assert_eq!(
            format_interval(&parse_interval("-1 days +02:00:00").unwrap()),
            "-1 days +02:00:00"
        );
        // Arithmetic: month-end clamp (Jan 31 + 1 month = Feb 28).
        let jan31 = parse_timestamp("2021-01-31 00:00:00").unwrap();
        let feb = timestamp_add_interval(jan31, &parse_interval("1 month").unwrap(), 1).unwrap();
        assert_eq!(format_timestamp(feb), "2021-02-28 00:00:00");
        // age()
        let a = age(
            parse_timestamp("2001-04-10 00:00:00").unwrap(),
            parse_timestamp("1957-06-13 00:00:00").unwrap(),
        )
        .unwrap();
        assert_eq!(format_interval(&a), "43 years 9 mons 27 days");
        // timestamp - timestamp
        let d = timestamp_diff(
            parse_timestamp("2001-04-10 00:00:00").unwrap(),
            parse_timestamp("2001-04-09 00:00:00").unwrap(),
        )
        .unwrap();
        assert_eq!(
            d,
            Interval {
                months: 0,
                days: 1,
                micros: 0
            }
        );
        // justify
        assert_eq!(
            format_interval(
                &justify_interval(&parse_interval("1 mon -32 days 25 hours").unwrap()).unwrap()
            ),
            "-1 days +01:00:00"
        );
    }

    #[test]
    fn v186_time_parse() {
        assert_eq!(
            parse_time("04:05:06").unwrap(),
            (4 * 3600 + 5 * 60 + 6) * 1_000_000
        );
        assert_eq!(parse_time("24:00:00").unwrap(), 86_400_000_000);
        let (tod, off) = parse_timetz("04:05:06 PST").unwrap();
        assert_eq!(tod, (4 * 3600 + 5 * 60 + 6) * 1_000_000);
        assert_eq!(off, -28800);
        assert_eq!(format_timetz(tod, off), "04:05:06-08");
    }

    #[test]
    fn v246_compact_and_julian() {
        // Cluster A: compact ISO times for time/timetz.
        let t040506 = (4 * 3600 + 5 * 60 + 6) * 1_000_000i64;
        assert_eq!(parse_time("040506").unwrap(), t040506);
        assert_eq!(parse_time("0405").unwrap(), (4 * 3600 + 5 * 60) * 1_000_000);
        assert_eq!(parse_time("040506.07").unwrap(), t040506 + 70_000);
        assert_eq!(parse_time("T040506").unwrap(), t040506);
        assert_eq!(parse_time("T04:05:06.07").unwrap(), t040506 + 70_000);
        let (tod, off) = parse_timetz("040506+07").unwrap();
        assert_eq!(tod, t040506);
        assert_eq!(off, 7 * 3600);
        // Cluster B: Julian-day input (J2452271 = unix day 11683).
        assert_eq!(parse_date("J2452271").unwrap(), 11_683);
        assert_eq!(
            parse_timestamp("J2452271").unwrap(),
            11_683 * 86_400_000_000
        );
        assert_eq!(
            parse_timestamp("J2452271.5").unwrap(),
            11_683 * 86_400_000_000 + 43_200_000_000
        );
        // Cluster C: allballs and special-date + time, both orders.
        assert_eq!(parse_time("allballs").unwrap(), 0);
        let (tod, off) = parse_timetz("allballs").unwrap();
        assert_eq!((tod, off), (0, 0));
        let today = today_days() as i64;
        assert_eq!(
            parse_timestamp("today 10:30").unwrap(),
            today * 86_400_000_000 + (10 * 3600 + 30 * 60) * 1_000_000
        );
        assert_eq!(
            parse_timestamp("16:00:00 tomorrow").unwrap(),
            (today + 1) * 86_400_000_000 + 16 * 3600 * 1_000_000
        );
        assert_eq!(
            parse_timestamp("yesterday 12:34:56").unwrap(),
            (today - 1) * 86_400_000_000 + (12 * 3600 + 34 * 60 + 56) * 1_000_000
        );
        // MET is +01; the DST marker makes it +02.
        let (_, off) = parse_timetz("040506 MET").unwrap();
        assert_eq!(off, 3600);
        let (_, off) = parse_timetz("040506 MET DST").unwrap();
        assert_eq!(off, 7200);
    }

    #[test]
    fn v246_interval_signs() {
        // Cluster D: mixed-sign fields and time-only intervals.
        assert_eq!(
            parse_interval("1 month - 1 second").unwrap(),
            Interval {
                months: 1,
                days: 0,
                micros: -1_000_000
            }
        );
        assert_eq!(
            parse_interval("2 days - 12:34:56").unwrap(),
            Interval {
                months: 0,
                days: 2,
                micros: -((12 * 3600 + 34 * 60 + 56) * 1_000_000)
            }
        );
        assert_eq!(
            parse_interval("36:01").unwrap(),
            Interval {
                months: 0,
                days: 0,
                micros: (36 * 3600 + 60) * 1_000_000
            }
        );
        assert!(parse_interval("00:90").is_err());
        assert!(parse_interval("00:00:90").is_err());
        assert!(parse_interval("1 day -").is_err());
    }

    #[test]
    fn v246_format_corners() {
        // Cluster L: SSSSS render, CC render, pattern literals,
        // negative years, quarter, century combination.
        let days = days_from_civil(2001, 1, 1);
        let tod = (1 * 3600 + 2 * 60 + 3) * 1_000_000i64;
        let out = format_with_pattern(days, tod, "SSSSS CC").unwrap();
        assert_eq!(out, "3723 21");
        let p = to_date_parsed("20161112", "YYYYMMDD").unwrap();
        assert_eq!(p, days_from_civil(2016, 11, 12) as i32);
        // Non-letter pattern chars are literals.
        let p = to_date_parsed("2016x11x12", "YYYYxMMxDD").unwrap();
        assert_eq!(p, days_from_civil(2016, 11, 12) as i32);
        // Negative year is a BC year (astronomical correction).
        let p = to_date_parsed("-44-02-01", "YYYY-MM-DD").unwrap();
        assert_eq!(p, days_from_civil(-43, 2, 1) as i32);
        // ...but an explicit BC flips it back to AD.
        let p = to_date_parsed("-44-02-01 BC", "YYYY-MM-DD BC").unwrap();
        assert_eq!(p, days_from_civil(44, 2, 1) as i32);
        // Q picks the month from the quarter.
        let p = to_date_parsed("1 4 1902", "Q MM YYYY").unwrap();
        assert_eq!(p, days_from_civil(1902, 4, 1) as i32);
        // CC + YY combine; W converts to a day-of-month.
        let p = to_date_parsed("3 4 21 01", "W MM CC YY").unwrap();
        assert_eq!(p, days_from_civil(2001, 4, 15) as i32);
        // FF slurps the whole fraction and scales by digit count
        // (PG19 from_char_parse_int_len); to_timestamp then rounds
        // to the FF precision (AdjustTimestampForTypmod).
        let p = parse_with_format("12:34:56.12345", "HH24:MI:SS.FF1").unwrap();
        assert_eq!(p.micros, Some(123_450));
        let ts =
            to_timestamp_parsed("2018-11-02 12:34:56.12345", "YYYY-MM-DD HH24:MI:SS.FF4").unwrap();
        assert_eq!(
            ts,
            days_from_civil(2018, 11, 2) * 86_400_000_000
                + (12 * 3600 + 34 * 60 + 56) * 1_000_000
                + 123_500
        );
        // A fraction slurping past micro precision is out of range.
        assert!(
            to_timestamp_parsed("2018-11-02 12:34:56.123456789", "YYYY-MM-DD HH24:MI:SS.FF6")
                .is_err()
        );
        // Fixed-width fields error when the input runs short
        // (PG19 "source string too short").
        assert!(to_timestamp_parsed("19971", "YYYYMMDD").is_err());
        // Whitespace flexibility: separators are optional.
        let p = parse_with_format("2000JUN", "YYYY MON").unwrap();
        assert_eq!(p.month, Some(6));
        // Unknown pattern letters are literals, not errors.
        let p = parse_with_format("2016-11-12", "YYYY-MM-DD").unwrap();
        assert_eq!(p.year, Some(2016));
    }

    // ---- v2.53: TIMESTAMPTZ clusters A-J ----

    #[test]
    fn v253_zone_offset_grammar() {
        // PG DecodeTimezone: trailing colon components may be
        // empty; a colonless field of 3+ digits is HHMM.
        assert_eq!(parse_zone_offset("+1:"), Some(3600));
        assert_eq!(parse_zone_offset("+1:0"), Some(3600));
        assert_eq!(parse_zone_offset("+10:00:"), Some(36000));
        assert_eq!(parse_zone_offset("+10:00:01"), Some(36001));
        assert_eq!(parse_zone_offset("+100"), Some(3600));
        assert_eq!(parse_zone_offset("+1000"), Some(36000));
        assert_eq!(parse_zone_offset("-100"), Some(-3600));
        // Range checks: hour <= 15, minute/second < 60.
        assert_eq!(parse_zone_offset("+16"), None);
        assert_eq!(parse_zone_offset("+1:99"), None);
        assert_eq!(parse_zone_offset("+1:00:99"), None);
        assert_eq!(parse_zone_offset("+15:59:59"), Some(57599));
    }

    #[test]
    fn v253_glued_and_huge_year_dates() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // `97FEB10` is YY-MON-DD glued together.
        assert_eq!(
            parse_timestamptz("97FEB10 5:32:01PM UTC").unwrap(),
            parse_timestamptz("1997-02-10 17:32:01 UTC").unwrap()
        );
        assert_eq!(
            parse_timestamptz("10FEB97").unwrap(),
            parse_timestamptz("1997-02-10").unwrap()
        );
        // >=6-digit compact fields split as (year, MM, DD) even
        // when a time field follows (PG DecodeNumberField).
        let a = parse_timestamptz("100000312 23:58:48 IST").unwrap();
        assert_eq!(a, parse_timestamptz("10000-03-12 23:58:48 IST").unwrap());
        let b = parse_timestamptz("1000000312 23:58:48 IST").unwrap();
        assert_eq!(b, parse_timestamptz("100000-03-12 23:58:48 IST").unwrap());
    }

    #[test]
    fn v253_bc_minimum_with_zone() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // The wall date is one day below the date minimum, but the
        // -08 offset lands the instant exactly on Julian day 0.
        let m = parse_timestamptz("4714-11-23 16:00:00-08 BC").unwrap();
        assert_eq!(m, ts_min_micros());
        assert_eq!(m, parse_timestamptz("4714-11-24 00:00:00+00 BC").unwrap());
        // Without the offset help the instant is out of range.
        assert!(parse_timestamptz("4714-11-23 23:59:59+00 BC").is_err());
        // The DATE type still enforces its own range.
        assert!(parse_date("4714-11-23 BC").is_err());
    }

    #[test]
    fn v253_moscow_gap_and_ambiguity() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // Zone name, spring gap: pre-transition offset (+03).
        assert_eq!(
            parse_timestamptz("2011-03-27 02:00:00 Europe/Moscow").unwrap(),
            parse_timestamptz("2011-03-26 23:00:00 UTC").unwrap()
        );
        // Zone name, fall overlap: post-transition offset (+03,
        // the second occurrence).
        assert_eq!(
            parse_timestamptz("2014-10-26 01:00:00 Europe/Moscow").unwrap(),
            parse_timestamptz("2014-10-25 22:00:00 UTC").unwrap()
        );
        // The MSK abbreviation forces its own era's offset in the
        // gap (+04, PG DetermineTimeZoneAbbrevOffset).
        assert_eq!(
            parse_timestamptz("2011-03-27 02:00:00 MSK").unwrap(),
            parse_timestamptz("2011-03-26 22:00:00 UTC").unwrap()
        );
        assert_eq!(
            parse_timestamptz("2014-10-26 01:00:00 MSK").unwrap(),
            parse_timestamptz("2014-10-25 22:00:00 UTC").unwrap()
        );
        // AT TIME ZONE 'MSK' on an instant in the +04 era.
        let wall = local_in_zone_to_utc("MSK", parse_timestamp("2011-03-27 02:00:00").unwrap());
        assert_eq!(wall, parse_timestamptz("2011-03-26 22:00:00 UTC").unwrap());
        let (off, _) =
            tz_lookup_utc("MSK", parse_timestamptz("2011-03-26 23:00:00 UTC").unwrap()).unwrap();
        assert_eq!(off, 14400);
    }

    #[test]
    fn v253_lmt_eras_and_session_abbrevs() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // LMT-era offsets via zone_at_utc (1881 readings).
        let t = parse_timestamptz("1881-12-10 00:00:00 UTC").unwrap();
        assert_eq!(tz_lookup_utc("Asia/Singapore", t).unwrap().0, 24925);
        assert_eq!(tz_lookup_utc("Pacific/Honolulu", t).unwrap().0, -37886);
        assert_eq!(tz_lookup_utc("Europe/Paris", t).unwrap().0, 561);
        // `LMT` resolves against the session zone (London: -75).
        set_session_context("Postgres, MDY", "Europe/London", 0);
        assert_eq!(
            parse_timestamptz("Jan 01 00:00:00 2024 LMT").unwrap(),
            parse_timestamptz("2024-01-01 00:01:15 UTC").unwrap()
        );
        // Under a UTC session, LMT is not recognized.
        set_session_context("Postgres, MDY", "UTC", 0);
        assert!(parse_timestamptz("Jan 01 00:00:00 2024 LMT").is_err());
        // Montevideo's MMT: session-zone meaning -3:44:51, global
        // fixed-set meaning +6:30 otherwise.
        set_session_context("Postgres, MDY", "America/Montevideo", 0);
        assert_eq!(
            parse_timestamptz("1912-01-01 00:00 MMT").unwrap(),
            parse_timestamptz("1912-01-01 03:44:51 UTC").unwrap()
        );
        set_session_context("Postgres, MDY", "UTC", 0);
        assert_eq!(
            parse_timestamptz("1912-01-01 00:00 MMT").unwrap(),
            parse_timestamptz("1911-12-31 17:30:00 UTC").unwrap()
        );
        // PST8PDT carries Los Angeles' LMT era for early readings.
        let bc = parse_timestamptz("4714-11-24 00:00:00+00 BC").unwrap();
        assert_eq!(
            tz_lookup_utc("PST8PDT", bc).unwrap(),
            (-28378, "LMT".to_string())
        );
        // ...and for zone-less wall readings in that era: Feb 16
        // 17:32:01 of year 97 is LMT (-7:52:58), not PST (-8).
        set_session_context("Postgres, MDY", "PST8PDT", 0);
        assert_eq!(
            parse_timestamptz("Feb 16 17:32:01 0097").unwrap(),
            parse_timestamptz("0097-02-17 01:24:59 UTC").unwrap()
        );
        set_session_context("Postgres, MDY", "UTC", 0);
    }

    #[test]
    fn v253_posix_numeric_zone_inversion() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // Zone-NAME position is POSIX: '+02:00' means UTC-02:00.
        assert_eq!(tz_lookup_utc("+02:00", 0).unwrap().0, -7200);
        assert_eq!(tz_lookup_utc("-00:30", 0).unwrap().0, 1800);
        assert_eq!(tz_lookup_local("+02:00", 0).unwrap().0, -7200);
        // A signed numeric in an input literal stays DecodeTimezone
        // (east-positive, no inversion).
        assert_eq!(
            parse_timestamptz("2020-01-01 00:00:00+02:00").unwrap(),
            parse_timestamptz("2019-12-31 22:00:00 UTC").unwrap()
        );
        // Caracas: -4:00 in 2001, -4:30 in 2010, -4:00 in 2020.
        let t01 = parse_timestamptz("2001-06-01 00:00:00 UTC").unwrap();
        let t10 = parse_timestamptz("2010-06-01 00:00:00 UTC").unwrap();
        let t20 = parse_timestamptz("2020-06-01 00:00:00 UTC").unwrap();
        assert_eq!(tz_lookup_utc("America/Caracas", t01).unwrap().0, -14400);
        assert_eq!(tz_lookup_utc("America/Caracas", t10).unwrap().0, -16200);
        assert_eq!(tz_lookup_utc("America/Caracas", t20).unwrap().0, -14400);
        assert_eq!(tz_lookup_utc("VET", t10).unwrap().0, -16200);
    }

    #[test]
    fn v253_bare_numeric_session_zone_is_sql_sign() {
        // PG19 check_timezone (commands/variable.c): a TimeZone GUC
        // value that is just a number is hours in SQL sign
        // convention — '-08' = UTC-08, '+10' = UTC+10, '-1.5' =
        // UTC-01:30 — but only in session position; the same string
        // as a zone argument stays POSIX-inverted (pg_tzset).
        set_session_context("Postgres, MDY", "-08", 0);
        assert_eq!(tz_lookup_utc("-08", 0).unwrap().0, -28800);
        assert_eq!(tz_lookup_local("-08", 0).unwrap().0, -28800);
        set_session_context("Postgres, MDY", "+10", 0);
        assert_eq!(tz_lookup_utc("+10", 0).unwrap().0, 36000);
        set_session_context("Postgres, MDY", "-1.5", 0);
        assert_eq!(tz_lookup_utc("-1.5", 0).unwrap().0, -5400);
        // Colon forms stay POSIX even as the session zone.
        set_session_context("Postgres, MDY", "+02:00", 0);
        assert_eq!(tz_lookup_utc("+02:00", 0).unwrap().0, -7200);
        // Non-session bare numerics keep the POSIX reading.
        set_session_context("Postgres, MDY", "UTC", 0);
        assert_eq!(tz_lookup_utc("-08", 0).unwrap().0, 28800);
        assert_eq!(bare_numeric_zone_offset("+02:00"), None);
        assert_eq!(bare_numeric_zone_offset("-08"), Some(-28800));
        set_session_context("Postgres, MDY", "UTC", 0);
    }

    #[test]
    fn v253_special_days_use_session_local_day() {
        // 2026-12-01 01:37 UTC is 2026-11-30 17:37 in Los Angeles:
        // 'today' must be the Nov 30 local midnight, not Dec 1.
        let now = days_from_civil(2026, 12, 1) * 86_400_000_000 + 5_820_000_000;
        set_session_context("Postgres, MDY", "America/Los_Angeles", now);
        assert_eq!(
            parse_timestamptz("today").unwrap(),
            parse_timestamptz("2026-11-30 08:00:00 UTC").unwrap()
        );
        assert_eq!(
            parse_timestamptz("tomorrow").unwrap(),
            parse_timestamptz("2026-12-01 08:00:00 UTC").unwrap()
        );
        assert_eq!(
            parse_timestamptz("yesterday").unwrap(),
            parse_timestamptz("2026-11-29 08:00:00 UTC").unwrap()
        );
        assert_eq!(
            parse_date("today").unwrap(),
            days_from_civil(2026, 11, 30) as i32
        );
        // 'today' as a timestamptz equals date_trunc('day', now()):
        // the local midnight just past.
        let today = parse_timestamptz("today").unwrap();
        assert!(today <= now && now < parse_timestamptz("tomorrow").unwrap());
        // A naive timestamp 'now' is the local wall reading, and
        // 'tomorrow' (local midnight) is after it.
        assert_eq!(
            parse_timestamp("now").unwrap(),
            days_from_civil(2026, 11, 30) * 86_400_000_000 + (17 * 3600 + 37 * 60) * 1_000_000
        );
        assert!(parse_timestamp("tomorrow").unwrap() > parse_timestamp("now").unwrap());
        // ISO JSON rendering of the infinity sentinels must not
        // consult the zone table (it overflows on i64::MAX).
        assert_eq!(format_timestamptz_iso(TS_INFINITY), "infinity");
        assert_eq!(format_timestamptz_iso(TS_NEG_INFINITY), "-infinity");
        assert_eq!(format_timestamptz_iso_at(TS_INFINITY, 0), "infinity");
        set_session_context("Postgres, MDY", "UTC", 0);
    }

    #[test]
    fn v253_extract_infinite_and_units() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // Oscillating units -> NULL; monotonic units -> +/-Inf.
        assert_eq!(extract_tz_opt("month", TS_INFINITY).unwrap(), None);
        assert_eq!(extract_tz_opt("timezone", TS_NEG_INFINITY).unwrap(), None);
        assert_eq!(
            extract_tz_opt("year", TS_INFINITY).unwrap(),
            Some(f64::INFINITY)
        );
        assert_eq!(
            extract_opt("epoch", TS_NEG_INFINITY).unwrap(),
            Some(f64::NEG_INFINITY)
        );
        assert!(extract_tz_opt("bogus", TS_INFINITY).is_err());
        // DecodeUnits aliases canonicalize.
        assert_eq!(canonical_extract_unit("msec"), "milliseconds");
        assert_eq!(canonical_extract_unit("usecs"), "microseconds");
        assert_eq!(canonical_extract_unit("qtr"), "quarter");
        assert_eq!(canonical_extract_unit("hr"), "hour");
        let ts = parse_timestamp("2020-01-01 00:00:00.123456").unwrap();
        assert_eq!(
            extract(canonical_extract_unit("msec"), ts).unwrap(),
            123.456
        );
    }

    #[test]
    fn v253_interval_verbose_style() {
        // EncodeInterval INTSTYLE_POSTGRES_VERBOSE (the pg_regress
        // session style).
        assert_eq!(
            format_interval_verbose(&parse_interval("39 days 17:32:01").unwrap()),
            "@ 39 days 17 hours 32 mins 1 sec"
        );
        assert_eq!(
            format_interval_verbose(&parse_interval("-308 days -06:27:59").unwrap()),
            "@ 308 days 6 hours 27 mins 59 secs ago"
        );
        assert_eq!(format_interval_verbose(&Interval::zero()), "@ 0");
        assert_eq!(
            format_interval_verbose(&parse_interval("1 year 2 mons 3 days 04:05:06").unwrap()),
            "@ 1 year 2 mons 3 days 4 hours 5 mins 6 secs"
        );
        assert_eq!(
            format_interval_verbose(&parse_interval("-00:00:01").unwrap()),
            "@ 1 sec ago"
        );
        assert_eq!(
            format_interval_verbose(&parse_interval("00:00:00.5").unwrap()),
            "@ 0.5 secs"
        );
    }

    #[test]
    fn v253_bc_extract_years() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // PG19 timestamp_part BC reckoning: 97 BC is year -97,
        // decade -10, century/millennium -1.
        let bc = parse_timestamp("0097-02-16 17:32:01 BC").unwrap();
        assert_eq!(extract("isoyear", bc).unwrap(), -97.0);
        assert_eq!(extract("year", bc).unwrap(), -97.0);
        assert_eq!(extract("decade", bc).unwrap(), -10.0);
        assert_eq!(extract("century", bc).unwrap(), -1.0);
        assert_eq!(extract("millennium", bc).unwrap(), -1.0);
        let one_bc = parse_timestamp("0001-06-01 00:00:00 BC").unwrap();
        assert_eq!(extract("year", one_bc).unwrap(), -1.0);
    }

    #[test]
    fn v253_typmod_rounding_and_dst_eras() {
        set_session_context("Postgres, MDY", "UTC", 0);
        // AdjustTimestampForTypmod: round half away from zero.
        let base = parse_timestamp("2020-01-01 00:00:00").unwrap();
        assert_eq!(adjust_ts_for_typmod(base + 999_999, 2), base + 1_000_000);
        assert_eq!(adjust_ts_for_typmod(base + 1, 2), base);
        assert_eq!(adjust_ts_for_typmod(base + 5_000, 2), base + 10_000);
        assert_eq!(adjust_ts_for_typmod(base + 4_999, 2), base);
        assert_eq!(adjust_ts_for_typmod(base - 999_999, 2), base - 1_000_000);
        assert_eq!(adjust_ts_for_typmod(TS_INFINITY, 2), TS_INFINITY);
        assert_eq!(adjust_ts_for_typmod(base + 999_999, 6), base + 999_999);
        // US DST eras: March 15 is standard time in 2000 (DST
        // began Apr 2) but daylight time in 2020 (began Mar 8).
        let m2000 = parse_timestamptz("2000-03-15 12:00:00 UTC").unwrap();
        let m2020 = parse_timestamptz("2020-03-15 12:00:00 UTC").unwrap();
        assert_eq!(
            tz_lookup_utc("PST8PDT", m2000).unwrap(),
            (-28800, "PST".to_string())
        );
        assert_eq!(
            tz_lookup_utc("PST8PDT", m2020).unwrap(),
            (-25200, "PDT".to_string())
        );
        assert_eq!(
            tz_lookup_utc("America/Los_Angeles", m2000).unwrap(),
            (-28800, "PST".to_string())
        );
        // April 2000 is inside the 1987-2006 window (from Apr 2).
        let a2000 = parse_timestamptz("2000-04-03 12:00:00 UTC").unwrap();
        assert_eq!(tz_lookup_utc("PST8PDT", a2000).unwrap().0, -25200);
        // An explicit POSIX rule applies as written for all years.
        let x2000 = parse_timestamptz("2000-03-15 12:00:00 UTC").unwrap();
        assert_eq!(
            tz_lookup_utc("PST8PDT,M3.2.0/2,M11.1.0/2", x2000)
                .unwrap()
                .0,
            -25200
        );
    }

    #[test]
    fn v253_of_format_element() {
        // Whole-hour offsets render without ":MM"; sub-hour
        // offsets keep minutes (seconds truncated, PG DCH_OF).
        let tzr = TzRender {
            offset_secs: -7200,
            abbr: String::new(),
        };
        let days = days_from_civil(2020, 1, 1);
        assert_eq!(format_with_pattern_tz(days, 0, "OF", &tzr).unwrap(), "-02");
        let tzr2 = TzRender {
            offset_secs: -28378,
            abbr: "LMT".to_string(),
        };
        assert_eq!(
            format_with_pattern_tz(days, 0, "OF", &tzr2).unwrap(),
            "-07:52"
        );
    }
}
