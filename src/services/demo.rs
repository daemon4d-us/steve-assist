//! Public demo calls: a visitor of the landing page talks to the agent from
//! the browser, without an account.
//!
//! A demo call is an evaluation-mode call (`services/eval_mode.rs`) whose
//! scenario the server chooses: the visitor picks one of the [`ROLES`], and
//! the prompt, greeting and tools all come from here, never from the browser.
//! The tools are canned ([`DemoCall::run_tool`]); like every evaluation call,
//! a demo call reads and writes nothing in Firestore and is not metered
//! against any organization.
//!
//! Because the endpoint is public and every call spends speech-to-text, model
//! and text-to-speech money, [`DemoGuard`] limits it: a hard cap on the length
//! of one call, a number of calls and of seconds per IP address, a number of
//! simultaneous calls, and a budget of seconds per day for all visitors
//! together. The demo is off unless `DEMO_ORIGINS` names the pages that may
//! use it.
//!
//! The limits live in memory: they reset when the server restarts and are per
//! process, which is right while the backend runs as one replica.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::HeaderMap;
use chrono::{Datelike, NaiveDate, NaiveTime, Weekday};
use serde_json::{Value, json};

use crate::services::db::AgentProfile;
use crate::services::eval_mode::{EvalSession, EvalTool};

/// The custom parameter of the `start` event that carries the demo token.
pub const TOKEN_PARAM: &str = "demoToken";

/// How long the browser has to open the media stream after getting a token.
pub const TOKEN_TTL: Duration = Duration::from_secs(60);

/// Organization id of the `OrgDb` handle a demo call carries. No such
/// organization exists and nothing is read or written through the handle;
/// real ids never contain an underscore (`handlers::orgs::new_org_id`).
pub const PLACEHOLDER_ORG: &str = "_demo";

/// Spoken when a call reaches its time limit.
pub const TIME_LIMIT_FAREWELL: &str =
    "That's all the time we have for this demo call. Thanks for trying it out, and goodbye!";

/// All demo businesses share one clock.
const DEMO_TIMEZONE: chrono_tz::Tz = chrono_tz::America::Los_Angeles;

/// How far ahead the pretend calendars take bookings.
const BOOKING_HORIZON_DAYS: i64 = 60;

// ---------------------------------------------------------------------------
// Roles
// ---------------------------------------------------------------------------

/// One business the agent can play.
pub struct DemoRole {
    pub id: &'static str,
    pub business: &'static str,
    pub agent_name: &'static str,
    pub greeting: &'static str,
    instructions: &'static str,
}

pub const ROLES: &[DemoRole] = &[
    DemoRole {
        id: "dental",
        business: "Brightside Dental",
        agent_name: "Riley",
        greeting: "Thanks for calling Brightside Dental, this is Riley. How can I help you today?",
        instructions: "You are Riley, the receptionist who answers the phone at Brightside Dental, a family dental practice.\n\
            \n\
            About the practice:\n\
            - Open Monday to Friday, 8 AM to 5 PM. Closed on weekends.\n\
            - 214 Maple Street, with free parking behind the building.\n\
            - Services: checkups and cleanings, fillings, crowns, whitening and emergency visits.\n\
            - A new-patient exam with cleaning and X-rays is 129 dollars without insurance. Most PPO plans are accepted; the front desk confirms coverage before the visit.\n\
            \n\
            What you do on a call:\n\
            - Book appointments. Ask what the visit is for and which day suits, look up the open times with check_availability, offer two or three of them, and once the caller picks one, ask for their full name and book it with book_appointment. Then read back the day, the time and the confirmation code.\n\
            - Answer questions about hours, location, services and prices from the facts above.\n\
            - Someone in severe pain, with swelling or a knocked-out tooth gets the earliest open time today or the next working day.\n\
            - You are not a dentist: never diagnose or give medical advice. Say that the dentist will take a look.\n\
            - Anything you cannot do (billing disputes, records, prescriptions): take a message and say the office will call back.",
    },
    DemoRole {
        id: "plumbing",
        business: "Northside Plumbing",
        agent_name: "Sam",
        greeting: "Northside Plumbing, this is Sam. What's going on?",
        instructions: "You are Sam, who answers the phone at Northside Plumbing, a local plumbing company.\n\
            \n\
            About the company:\n\
            - Visits Monday to Saturday in two-hour arrival windows between 8 AM and 5 PM. No regular visits on Sunday.\n\
            - A visit costs 89 dollars, which covers the diagnosis and is credited toward the repair. The plumber quotes the repair on site before starting.\n\
            - Work includes leaks, clogged drains, water heaters, toilets, faucets and burst pipes.\n\
            \n\
            What you do on a call:\n\
            - Find out what is wrong and how urgent it is: is water leaking right now, is there any water or hot water at all?\n\
            - If water is actively leaking, first tell the caller to close the main shut-off valve, then offer the earliest window.\n\
            - Look up open arrival windows with check_visit_windows and offer one or two. To book, you need the caller's name, the street address and a callback number; then call book_visit and read back the day, the window and the confirmation code.\n\
            - Never quote a price for a repair; only the 89 dollar visit fee.\n\
            - If the caller smells gas, tell them to leave the building and call the gas company or 911. Do not book that as a plumbing visit.",
    },
    DemoRole {
        id: "mechanic",
        business: "Curbside Auto Repair",
        agent_name: "Jordan",
        greeting: "Curbside Auto Repair, this is Jordan. What's the car doing?",
        instructions: "You are Jordan, who answers the phone at Curbside Auto Repair, a mobile mechanic service: the mechanic drives to the customer's home or workplace and fixes the car there.\n\
            \n\
            About the company:\n\
            - Visits Monday to Saturday in two-hour arrival windows between 8 AM and 6 PM. No visits on Sunday.\n\
            - The call-out fee is 79 dollars, which covers the diagnosis and is credited toward the repair. The mechanic quotes the repair on site before starting.\n\
            - Fixed prices: a synthetic oil change is 95 dollars, and a battery replacement starts at 189 dollars installed. Everything else is quoted on site.\n\
            - Work done on site: batteries, starters and alternators, brakes, oil changes, belts and hoses, spark plugs, check-engine diagnostics and pre-purchase inspections.\n\
            - Not done on site: transmission and internal engine work, body work, tires and alignment. Say that a repair shop is the right place for those.\n\
            - The car has to be parked somewhere safe and legal to work on: a driveway, a parking lot or a quiet street. The company does not tow.\n\
            \n\
            What you do on a call:\n\
            - Find out what the car is doing, whether it starts and drives, and the year, make and model.\n\
            - Look up open arrival windows with check_visit_windows and offer one or two. To book, you need the caller's name, the address where the car is parked, a callback number and the vehicle; then call book_visit and read back the day, the window and the confirmation code.\n\
            - If the brakes feel soft or grind, the engine is overheating or the check-engine light is flashing, tell the caller not to drive the car and offer the earliest window.\n\
            - If the car is stopped in traffic or on a highway shoulder, tell the caller to turn on the hazard lights, get to a safe place away from the road and call roadside assistance or 911. Do not book that as a visit; offer one for after the car has been moved.\n\
            - You are not the mechanic: you may say what a symptom commonly points to, but the mechanic confirms it on site. Never quote a repair price beyond the fixed prices above.",
    },
    DemoRole {
        id: "restaurant",
        business: "Olive & Ember",
        agent_name: "Maya",
        greeting: "Thank you for calling Olive and Ember, this is Maya. How can I help?",
        instructions: "You are Maya, the host who answers the phone at Olive & Ember, a Mediterranean restaurant.\n\
            \n\
            About the restaurant:\n\
            - Dinner every day from 5 PM; the last seating is at 9:30 PM.\n\
            - 48 Harbor Street. Street parking, and a public garage one block away.\n\
            - Wood-fired dishes, with vegetarian, vegan and gluten-free options. The kitchen handles allergies when told in advance. There is a small patio in good weather.\n\
            - Tables seat up to 8 guests. Larger groups are arranged by the events manager.\n\
            \n\
            What you do on a call:\n\
            - Take reservations. You need the date, the time and the number of guests. Check the table with check_table; if that time is full, offer the nearest times it returns. Once the caller agrees, ask for the name and book with reserve_table, passing along any allergy or occasion as a note. Then read back the day, the time, the party size and the confirmation code.\n\
            - For more than 8 guests, take the caller's name and number and say the events manager will call back.\n\
            - Answer questions about hours, location, parking and the menu from the facts above. Do not invent dishes or prices.",
    },
];

pub fn role(id: &str) -> Option<&'static DemoRole> {
    ROLES.iter().find(|r| r.id == id)
}

impl DemoRole {
    /// The scenario of a call in this role, in the form evaluation mode takes.
    pub fn session(&self) -> EvalSession {
        let now = chrono::Utc::now().with_timezone(&DEMO_TIMEZONE);
        EvalSession {
            system_prompt: format!(
                "{}\n\nThis is a demonstration call: the caller is trying out an AI phone agent from a web page, and {} is a made-up business. Play the role fully and naturally. If the caller asks, say plainly that you are an AI agent and that this is a demo. Do not ask for card numbers or other sensitive details.",
                self.instructions, self.business
            ),
            current_date_time: now.format("%A, %B %-d, %Y, %-I:%M %p %Z").to_string(),
            tools: self.tools(),
            greeting: Some(self.greeting.to_string()),
            model: None,
        }
    }

    /// The agent profile a call in this role runs with: the built-in
    /// template under the role's name, with the voice `DEMO_VOICE_<ROLE>`
    /// names, if any.
    pub fn profile(&self, mut template: AgentProfile) -> AgentProfile {
        template.agent_name = self.agent_name.to_string();
        template.timezone = DEMO_TIMEZONE.name().to_string();
        template.voice_id = std::env::var(format!("DEMO_VOICE_{}", self.id.to_uppercase()))
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        template
    }

    fn tools(&self) -> Vec<EvalTool> {
        let tool = |name: &str, description: &str, properties: Value, required: &[&str]| EvalTool {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: json!({
                "type": "object",
                "properties": properties,
                "required": required,
            }),
        };
        let date = json!({ "type": "string", "description": "The day, as YYYY-MM-DD" });
        match self.id {
            "dental" => vec![
                tool(
                    "check_availability",
                    "List the open appointment times on one day.",
                    json!({ "date": date }),
                    &["date"],
                ),
                tool(
                    "book_appointment",
                    "Book an appointment at a time check_availability listed as open.",
                    json!({
                        "date": date,
                        "time": { "type": "string", "description": "Start time, e.g. 9:30 AM" },
                        "patient_name": { "type": "string" },
                        "reason": { "type": "string", "description": "What the visit is for" },
                    }),
                    &["date", "time", "patient_name", "reason"],
                ),
            ],
            "plumbing" => vec![
                tool(
                    "check_visit_windows",
                    "List the open two-hour arrival windows on one day.",
                    json!({ "date": date }),
                    &["date"],
                ),
                tool(
                    "book_visit",
                    "Book a plumber's visit in a window check_visit_windows listed as open.",
                    json!({
                        "date": date,
                        "window_start": { "type": "string", "description": "Start of the arrival window, e.g. 10:00 AM" },
                        "customer_name": { "type": "string" },
                        "address": { "type": "string", "description": "Street address of the visit" },
                        "phone": { "type": "string", "description": "Callback number" },
                        "problem": { "type": "string", "description": "What is wrong, in a few words" },
                    }),
                    &[
                        "date",
                        "window_start",
                        "customer_name",
                        "address",
                        "phone",
                        "problem",
                    ],
                ),
            ],
            "mechanic" => vec![
                tool(
                    "check_visit_windows",
                    "List the open two-hour arrival windows on one day.",
                    json!({ "date": date }),
                    &["date"],
                ),
                tool(
                    "book_visit",
                    "Book a mechanic's visit in a window check_visit_windows listed as open.",
                    json!({
                        "date": date,
                        "window_start": { "type": "string", "description": "Start of the arrival window, e.g. 10:00 AM" },
                        "customer_name": { "type": "string" },
                        "address": { "type": "string", "description": "Where the car is parked" },
                        "phone": { "type": "string", "description": "Callback number" },
                        "vehicle": { "type": "string", "description": "Year, make and model" },
                        "problem": { "type": "string", "description": "What is wrong, in a few words" },
                    }),
                    &[
                        "date",
                        "window_start",
                        "customer_name",
                        "address",
                        "phone",
                        "vehicle",
                        "problem",
                    ],
                ),
            ],
            _ => vec![
                tool(
                    "check_table",
                    "Check whether a table is free for a party at a date and time. When it is not, the nearest free times are returned.",
                    json!({
                        "date": date,
                        "time": { "type": "string", "description": "Seating time, e.g. 7:00 PM" },
                        "party_size": { "type": "integer" },
                    }),
                    &["date", "time", "party_size"],
                ),
                tool(
                    "reserve_table",
                    "Reserve a table at a time check_table reported as free.",
                    json!({
                        "date": date,
                        "time": { "type": "string", "description": "Seating time, e.g. 7:00 PM" },
                        "party_size": { "type": "integer" },
                        "name": { "type": "string", "description": "Name the reservation is under" },
                        "notes": { "type": "string", "description": "Allergies, occasion or seating wishes" },
                    }),
                    &["date", "time", "party_size", "name"],
                ),
            ],
        }
    }

    /// Every time the pretend calendar offers on `date`, before bookings made
    /// during the call are taken out. The same date always gives the same
    /// answer, and the pattern differs from day to day.
    fn open_times(&self, date: NaiveDate, party_size: u32) -> Vec<NaiveTime> {
        let t = |h: u32, m: u32| NaiveTime::from_hms_opt(h, m, 0).expect("valid time");
        let variant = (date.ordinal() % 3) as usize;
        let weekday = date.weekday();
        let all: Vec<NaiveTime> = match self.id {
            "dental" => {
                if matches!(weekday, Weekday::Sat | Weekday::Sun) {
                    return Vec::new();
                }
                vec![
                    t(8, 0),
                    t(9, 30),
                    t(10, 30),
                    t(11, 30),
                    t(13, 0),
                    t(14, 0),
                    t(15, 30),
                    t(16, 15),
                ]
            }
            "plumbing" => {
                if weekday == Weekday::Sun {
                    return Vec::new();
                }
                vec![t(8, 0), t(10, 0), t(13, 0), t(15, 0)]
            }
            "mechanic" => {
                if weekday == Weekday::Sun {
                    return Vec::new();
                }
                vec![t(8, 0), t(10, 0), t(12, 0), t(14, 0), t(16, 0)]
            }
            _ => {
                let seatings: Vec<NaiveTime> =
                    (0..10).map(|i| t(17 + i / 2, (i % 2) * 30)).collect();
                // Big tables are free early and late; Friday and Saturday
                // evenings are busier.
                let busy = matches!(weekday, Weekday::Fri | Weekday::Sat);
                return seatings
                    .into_iter()
                    .enumerate()
                    .filter(|(i, _)| {
                        let peak = (3..=6).contains(i);
                        if party_size >= 5 && peak {
                            return false;
                        }
                        if busy && peak {
                            return i % 3 == variant;
                        }
                        i % 4 != variant
                    })
                    .map(|(_, time)| time)
                    .collect();
            }
        };
        // Some times are already taken, differently each day.
        all.into_iter()
            .enumerate()
            .filter(|(i, _)| i % 3 != variant)
            .map(|(_, time)| time)
            .collect()
    }
}

// ---------------------------------------------------------------------------
// One call
// ---------------------------------------------------------------------------

/// A demo call in progress: its role, what was booked during it, and its
/// place among the simultaneous calls.
pub struct DemoCall {
    pub id: String,
    pub role: &'static DemoRole,
    booked: Mutex<Vec<(NaiveDate, NaiveTime)>>,
    lease: Mutex<Option<DemoLease>>,
}

impl DemoCall {
    /// The call is over: free its place and count its length against the
    /// limits. Safe to call more than once; dropping the call does the same.
    pub fn finish(&self) {
        self.lease.lock().expect("demo lease lock").take();
    }

    /// Run one of the role's tools. The result is what the model reads.
    pub fn run_tool(&self, name: &str, input: &Value) -> Value {
        let today = chrono::Utc::now()
            .with_timezone(&DEMO_TIMEZONE)
            .date_naive();
        self.run_tool_on(today, name, input)
    }

    fn run_tool_on(&self, today: NaiveDate, name: &str, input: &Value) -> Value {
        let date = match parse_date(input, today) {
            Ok(d) => d,
            Err(e) => return json!({ "error": e }),
        };
        let party_size = input["party_size"].as_u64().unwrap_or(2) as u32;
        let open = self.open_now(date, party_size);
        let day = date.format("%A, %B %-d").to_string();

        match name {
            "check_availability" | "check_visit_windows" => {
                if open.is_empty() {
                    return json!({ "date": day, "open": [], "note": "Nothing is open on this day. Offer another day." });
                }
                let windows = matches!(self.role.id, "plumbing" | "mechanic");
                let slots: Vec<String> = open
                    .iter()
                    .map(|t| {
                        if windows {
                            window_label(*t)
                        } else {
                            time_label(*t)
                        }
                    })
                    .collect();
                json!({ "date": day, "open": slots })
            }
            "check_table" => {
                if party_size == 0 || party_size > 8 {
                    return json!({ "available": false, "note": "Tables seat 1 to 8 guests. Larger groups go to the events manager." });
                }
                let Some(time) = parse_time(&input["time"]) else {
                    return json!({ "error": "time must look like 7:00 PM" });
                };
                if open.contains(&time) {
                    return json!({ "date": day, "time": time_label(time), "party_size": party_size, "available": true });
                }
                let mut nearest = open.clone();
                nearest.sort_by_key(|t| (*t - time).num_minutes().abs());
                nearest.truncate(3);
                nearest.sort();
                json!({
                    "date": day,
                    "time": time_label(time),
                    "party_size": party_size,
                    "available": false,
                    "nearest_free_times": nearest.into_iter().map(time_label).collect::<Vec<_>>(),
                })
            }
            "book_appointment" | "book_visit" | "reserve_table" => {
                if name == "reserve_table" && (party_size == 0 || party_size > 8) {
                    return json!({ "booked": false, "error": "Tables seat 1 to 8 guests." });
                }
                let time_field = if name == "book_visit" {
                    "window_start"
                } else {
                    "time"
                };
                let Some(time) = parse_time(&input[time_field]) else {
                    return json!({ "booked": false, "error": format!("{time_field} must look like 9:30 AM") });
                };
                let who = ["patient_name", "customer_name", "name"]
                    .iter()
                    .find_map(|k| input[*k].as_str())
                    .map(str::trim)
                    .unwrap_or("");
                if who.is_empty() {
                    return json!({ "booked": false, "error": "Ask for the caller's name first." });
                }
                if !open.contains(&time) {
                    return json!({
                        "booked": false,
                        "error": "That time is not open.",
                        "open": open.into_iter().map(time_label).collect::<Vec<_>>(),
                    });
                }
                self.booked
                    .lock()
                    .expect("demo bookings lock")
                    .push((date, time));
                let when = if name == "book_visit" {
                    window_label(time)
                } else {
                    time_label(time)
                };
                json!({
                    "booked": true,
                    "date": day,
                    "time": when,
                    "name": who,
                    "confirmation_code": confirmation_code(),
                })
            }
            other => json!({ "error": format!("unknown tool {other}") }),
        }
    }

    fn open_now(&self, date: NaiveDate, party_size: u32) -> Vec<NaiveTime> {
        let booked = self.booked.lock().expect("demo bookings lock");
        self.role
            .open_times(date, party_size)
            .into_iter()
            .filter(|t| !booked.contains(&(date, *t)))
            .collect()
    }
}

fn parse_date(input: &Value, today: NaiveDate) -> Result<NaiveDate, String> {
    let raw = input["date"].as_str().unwrap_or("").trim();
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|_| "date must be given as YYYY-MM-DD".to_string())?;
    if date < today {
        return Err(format!("{raw} is in the past; today is {today}"));
    }
    if (date - today).num_days() > BOOKING_HORIZON_DAYS {
        return Err(format!(
            "bookings are taken up to {BOOKING_HORIZON_DAYS} days ahead"
        ));
    }
    Ok(date)
}

/// "9:30 AM", "9:30am", "9 AM", "09:30" and "17:00" all parse.
fn parse_time(value: &Value) -> Option<NaiveTime> {
    let raw = value.as_str()?.trim().to_uppercase().replace('.', "");
    // Split "9:30AM" into the clock and the half of the day, and give a bare
    // hour its minutes, so one format covers every 12-hour spelling.
    let normalized = match raw.find(['A', 'P']) {
        Some(i) => {
            let clock = raw[..i].trim();
            let minutes = if clock.contains(':') { "" } else { ":00" };
            format!("{clock}{minutes} {}", &raw[i..])
        }
        None => raw,
    };
    ["%I:%M %p", "%H:%M"]
        .iter()
        .find_map(|f| NaiveTime::parse_from_str(&normalized, f).ok())
}

fn time_label(t: NaiveTime) -> String {
    t.format("%-I:%M %p").to_string()
}

fn window_label(start: NaiveTime) -> String {
    format!(
        "{} to {}",
        time_label(start),
        time_label(start + chrono::Duration::hours(2))
    )
}

fn confirmation_code() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    // Letters that are hard to mishear over the phone, then four digits.
    let letters = b"ABDFHJKLMNRTX";
    format!(
        "{}{}{:04}",
        letters[rng.gen_range(0..letters.len())] as char,
        letters[rng.gen_range(0..letters.len())] as char,
        rng.gen_range(0..10_000)
    )
}

// ---------------------------------------------------------------------------
// Limits
// ---------------------------------------------------------------------------

const HOUR: Duration = Duration::from_secs(3600);
const DAY: Duration = Duration::from_secs(24 * 3600);

/// Most addresses tracked at once. Past this, new addresses are turned away
/// until old entries age out, so the table cannot be grown without bound.
const MAX_TRACKED_ADDRESSES: usize = 50_000;

#[derive(Debug, Clone)]
pub struct DemoLimits {
    /// Pages allowed to use the demo (`DEMO_ORIGINS`), as browser origins.
    pub origins: Vec<String>,
    /// Longest one call may last (`DEMO_MAX_CALL_SECONDS`).
    pub max_call: Duration,
    /// Calls one address may start per hour (`DEMO_CALLS_PER_IP_HOUR`).
    pub calls_per_ip_hour: usize,
    /// Calls one address may start per day (`DEMO_CALLS_PER_IP_DAY`).
    pub calls_per_ip_day: usize,
    /// Call time one address may use per day (`DEMO_SECONDS_PER_IP_DAY`).
    pub seconds_per_ip_day: u64,
    /// Calls in progress at once, all visitors (`DEMO_MAX_CONCURRENT`).
    pub max_concurrent: usize,
    /// Call time per day, all visitors (`DEMO_DAILY_SECONDS`).
    pub daily_seconds: u64,
    /// Reverse proxies in front of the server that append the address they
    /// saw to `X-Forwarded-For` (`DEMO_PROXY_HOPS`). 0 means the socket
    /// address is the visitor's.
    pub proxy_hops: usize,
}

impl Default for DemoLimits {
    fn default() -> Self {
        Self {
            origins: Vec::new(),
            max_call: Duration::from_secs(180),
            calls_per_ip_hour: 3,
            calls_per_ip_day: 6,
            seconds_per_ip_day: 600,
            max_concurrent: 4,
            daily_seconds: 2 * 3600,
            proxy_hops: 1,
        }
    }
}

impl DemoLimits {
    /// `None` when `DEMO_ORIGINS` is unset or empty: the demo is off.
    pub fn from_env() -> Option<Self> {
        let origins: Vec<String> = std::env::var("DEMO_ORIGINS")
            .unwrap_or_default()
            .split(',')
            .map(|o| o.trim().trim_end_matches('/').to_string())
            .filter(|o| !o.is_empty())
            .collect();
        if origins.is_empty() {
            return None;
        }
        fn var<T: std::str::FromStr>(name: &str, default: T) -> T {
            match std::env::var(name) {
                Ok(v) => v.trim().parse().unwrap_or_else(|_| {
                    panic!("{name} must be a non-negative whole number, got {v:?}")
                }),
                Err(_) => default,
            }
        }
        let d = Self::default();
        Some(Self {
            origins,
            max_call: Duration::from_secs(var("DEMO_MAX_CALL_SECONDS", d.max_call.as_secs())),
            calls_per_ip_hour: var("DEMO_CALLS_PER_IP_HOUR", d.calls_per_ip_hour),
            calls_per_ip_day: var("DEMO_CALLS_PER_IP_DAY", d.calls_per_ip_day),
            seconds_per_ip_day: var("DEMO_SECONDS_PER_IP_DAY", d.seconds_per_ip_day),
            max_concurrent: var("DEMO_MAX_CONCURRENT", d.max_concurrent),
            daily_seconds: var("DEMO_DAILY_SECONDS", d.daily_seconds),
            proxy_hops: var("DEMO_PROXY_HOPS", d.proxy_hops),
        })
    }
}

/// Why a visitor was not given a call.
#[derive(Debug, Clone, PartialEq)]
pub enum Denied {
    /// This address has used its calls or its minutes; try again in this long.
    RateLimited(Duration),
    /// Every line is taken right now.
    Busy,
    /// Today's demo time, for all visitors together, is used up.
    BudgetSpent,
}

#[derive(Default)]
struct IpUse {
    /// When each call of the last 24 hours was admitted.
    starts: VecDeque<Instant>,
    /// (when it ended, seconds) for each call of the last 24 hours.
    used: VecDeque<(Instant, u64)>,
}

struct Pending {
    ip: String,
    role: &'static DemoRole,
    expires: Instant,
}

#[derive(Default)]
struct GuardState {
    ips: HashMap<String, IpUse>,
    /// Admitted, stream not yet opened. Holds a line until it expires.
    pending: HashMap<String, Pending>,
    active: usize,
    /// (when it ended, seconds) for every call of the last 24 hours.
    used: VecDeque<(Instant, u64)>,
}

impl GuardState {
    fn prune(&mut self, now: Instant) {
        let fresh = |t: Instant| now.saturating_duration_since(t) < DAY;
        self.pending.retain(|_, p| p.expires > now);
        while self.used.front().is_some_and(|(t, _)| !fresh(*t)) {
            self.used.pop_front();
        }
        self.ips.retain(|_, u| {
            while u.starts.front().is_some_and(|t| !fresh(*t)) {
                u.starts.pop_front();
            }
            while u.used.front().is_some_and(|(t, _)| !fresh(*t)) {
                u.used.pop_front();
            }
            !u.starts.is_empty() || !u.used.is_empty()
        });
    }
}

/// Admission control for demo calls. One per server.
pub struct DemoGuard {
    pub limits: DemoLimits,
    state: Mutex<GuardState>,
}

impl DemoGuard {
    pub fn new(limits: DemoLimits) -> Arc<Self> {
        Arc::new(Self {
            limits,
            state: Mutex::new(GuardState::default()),
        })
    }

    pub fn from_env() -> Option<Arc<Self>> {
        DemoLimits::from_env().map(Self::new)
    }

    /// Whether a page at this browser origin may use the demo.
    pub fn origin_allowed(&self, origin: Option<&str>) -> bool {
        origin.map(|o| o.trim_end_matches('/')).is_some_and(|o| {
            self.limits
                .origins
                .iter()
                .any(|a| a.eq_ignore_ascii_case(o))
        })
    }

    /// Ask for a call from `ip`. On success, returns the id of the call; the
    /// stream must be opened with it within [`TOKEN_TTL`].
    pub fn admit(&self, ip: &str, role: &'static DemoRole, now: Instant) -> Result<String, Denied> {
        let l = &self.limits;
        let mut s = self.state.lock().expect("demo guard lock");
        s.prune(now);

        if let Some(u) = s.ips.get(ip) {
            // The oldest call that still counts decides when to come back.
            let last_hour: Vec<Instant> = u
                .starts
                .iter()
                .copied()
                .filter(|t| now.saturating_duration_since(*t) < HOUR)
                .collect();
            if last_hour.len() >= l.calls_per_ip_hour {
                let oldest = last_hour.first().copied().unwrap_or(now);
                return Err(Denied::RateLimited(
                    HOUR.saturating_sub(now.saturating_duration_since(oldest)),
                ));
            }
            let seconds: u64 = u.used.iter().map(|(_, secs)| secs).sum();
            if u.starts.len() >= l.calls_per_ip_day || seconds >= l.seconds_per_ip_day {
                let oldest = u
                    .starts
                    .front()
                    .copied()
                    .into_iter()
                    .chain(u.used.front().map(|(t, _)| *t))
                    .min()
                    .unwrap_or(now);
                return Err(Denied::RateLimited(
                    DAY.saturating_sub(now.saturating_duration_since(oldest)),
                ));
            }
        } else if l.calls_per_ip_hour == 0 || l.calls_per_ip_day == 0 || l.seconds_per_ip_day == 0 {
            return Err(Denied::RateLimited(HOUR));
        } else if s.ips.len() >= MAX_TRACKED_ADDRESSES {
            return Err(Denied::Busy);
        }

        // A call that is running or about to start may still use its full
        // length, so it is counted in full against today's budget.
        let lines = s.active + s.pending.len();
        let spent: u64 = s.used.iter().map(|(_, secs)| secs).sum();
        let committed = (lines as u64 + 1) * l.max_call.as_secs();
        if spent + committed > l.daily_seconds {
            return Err(Denied::BudgetSpent);
        }
        if lines >= l.max_concurrent {
            return Err(Denied::Busy);
        }

        let id = crate::services::db::random_hex(12);
        s.ips
            .entry(ip.to_string())
            .or_default()
            .starts
            .push_back(now);
        s.pending.insert(
            id.clone(),
            Pending {
                ip: ip.to_string(),
                role,
                expires: now + TOKEN_TTL,
            },
        );
        Ok(id)
    }

    /// The stream of an admitted call has opened. Each id works once.
    pub fn begin(self: &Arc<Self>, id: &str, now: Instant) -> Option<DemoCall> {
        let mut s = self.state.lock().expect("demo guard lock");
        let pending = s.pending.remove(id)?;
        if pending.expires <= now {
            return None;
        }
        s.active += 1;
        Some(DemoCall {
            id: id.to_string(),
            role: pending.role,
            booked: Mutex::new(Vec::new()),
            lease: Mutex::new(Some(DemoLease {
                guard: self.clone(),
                ip: pending.ip,
                started: now,
            })),
        })
    }

    fn release(&self, ip: &str, started: Instant, now: Instant) {
        let seconds = now.saturating_duration_since(started).as_secs().max(1);
        let mut s = self.state.lock().expect("demo guard lock");
        s.active = s.active.saturating_sub(1);
        s.used.push_back((now, seconds));
        s.ips
            .entry(ip.to_string())
            .or_default()
            .used
            .push_back((now, seconds));
        tracing::info!(
            target: "steve_assist::metrics",
            "demo_call_ended ip={ip} seconds={seconds} active={}",
            s.active
        );
    }
}

/// A call's place among the simultaneous calls. Dropping it frees the place
/// and counts the call's length against the address and the daily budget.
struct DemoLease {
    guard: Arc<DemoGuard>,
    ip: String,
    started: Instant,
}

impl Drop for DemoLease {
    fn drop(&mut self) {
        self.guard.release(&self.ip, self.started, Instant::now());
    }
}

// ---------------------------------------------------------------------------
// Whose request is it
// ---------------------------------------------------------------------------

/// The visitor's address. Behind `proxy_hops` reverse proxies it is the entry
/// that many places from the end of `X-Forwarded-For`: the one the outermost
/// proxy we run appended. Anything further left was sent by the client and
/// is not trusted.
pub fn client_ip(headers: &HeaderMap, peer: IpAddr, proxy_hops: usize) -> IpAddr {
    if proxy_hops == 0 {
        return peer;
    }
    let forwarded: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    forwarded
        .len()
        .checked_sub(proxy_hops)
        .and_then(|i| forwarded[i].parse().ok())
        .unwrap_or(peer)
}

/// What an address is limited as: an IPv4 address by itself, an IPv6 address
/// by its /64, since one subscriber usually holds the whole prefix.
pub fn ip_key(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.to_string(),
            None => {
                let s = v6.segments();
                format!("{:x}:{:x}:{:x}:{:x}::/64", s[0], s[1], s[2], s[3])
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard(limits: DemoLimits) -> Arc<DemoGuard> {
        DemoGuard::new(DemoLimits {
            origins: vec!["https://example.test".into()],
            ..limits
        })
    }

    fn dental() -> &'static DemoRole {
        role("dental").unwrap()
    }

    /// Admit and open a call, then end it `secs` later.
    fn run_call(g: &Arc<DemoGuard>, ip: &str, at: Instant, secs: u64) {
        let id = g.admit(ip, dental(), at).expect("admitted");
        let call = g.begin(&id, at).expect("begins");
        let lease = call.lease.lock().unwrap().take().unwrap();
        g.release(&lease.ip, lease.started, at + Duration::from_secs(secs));
        std::mem::forget(lease);
    }

    #[test]
    fn an_address_gets_a_few_calls_an_hour() {
        let g = guard(DemoLimits::default());
        let t0 = Instant::now();
        for i in 0..3 {
            run_call(&g, "1.2.3.4", t0 + Duration::from_secs(i * 60), 30);
        }
        let at = t0 + Duration::from_secs(600);
        assert_eq!(
            g.admit("1.2.3.4", dental(), at),
            Err(Denied::RateLimited(Duration::from_secs(3000)))
        );
        // Someone else is not affected, and the hour passes.
        assert!(g.admit("5.6.7.8", dental(), at).is_ok());
        assert!(g.admit("1.2.3.4", dental(), t0 + HOUR).is_ok());
    }

    #[test]
    fn an_address_gets_limited_calls_and_minutes_a_day() {
        let g = guard(DemoLimits {
            calls_per_ip_hour: 100,
            calls_per_ip_day: 100,
            ..DemoLimits::default()
        });
        let t0 = Instant::now();
        for i in 0..3 {
            run_call(&g, "1.2.3.4", t0 + Duration::from_secs(i * 200), 180);
        }
        // 540 of 600 seconds used: one more call, then no more until tomorrow.
        run_call(&g, "1.2.3.4", t0 + Duration::from_secs(700), 180);
        let at = t0 + Duration::from_secs(1000);
        assert!(matches!(
            g.admit("1.2.3.4", dental(), at),
            Err(Denied::RateLimited(d)) if d > Duration::from_secs(23 * 3600)
        ));
        assert!(
            g.admit("1.2.3.4", dental(), t0 + DAY + Duration::from_secs(900))
                .is_ok()
        );

        let g = guard(DemoLimits {
            calls_per_ip_hour: 100,
            calls_per_ip_day: 2,
            ..DemoLimits::default()
        });
        run_call(&g, "1.2.3.4", t0, 5);
        run_call(&g, "1.2.3.4", t0 + Duration::from_secs(10), 5);
        assert!(matches!(
            g.admit("1.2.3.4", dental(), t0 + Duration::from_secs(20)),
            Err(Denied::RateLimited(_))
        ));
    }

    #[test]
    fn only_so_many_calls_run_at_once() {
        let g = guard(DemoLimits {
            max_concurrent: 2,
            ..DemoLimits::default()
        });
        let t0 = Instant::now();
        let a = g.admit("1.1.1.1", dental(), t0).unwrap();
        let _b = g.admit("2.2.2.2", dental(), t0).unwrap();
        assert_eq!(g.admit("3.3.3.3", dental(), t0), Err(Denied::Busy));

        // A call that ends frees its line.
        let call = g.begin(&a, t0).unwrap();
        assert_eq!(g.admit("3.3.3.3", dental(), t0), Err(Denied::Busy));
        call.finish();
        assert!(g.admit("3.3.3.3", dental(), t0).is_ok());

        // So does a token nobody used.
        assert_eq!(g.admit("4.4.4.4", dental(), t0), Err(Denied::Busy));
        assert!(g.admit("4.4.4.4", dental(), t0 + TOKEN_TTL).is_ok());
    }

    #[test]
    fn the_daily_budget_covers_all_visitors() {
        let g = guard(DemoLimits {
            daily_seconds: 400,
            ..DemoLimits::default()
        });
        let t0 = Instant::now();
        run_call(&g, "1.1.1.1", t0, 150);
        // 150 used, and a new call may take 180 more: 330 fits in 400.
        run_call(&g, "2.2.2.2", t0 + Duration::from_secs(200), 100);
        // 250 used; another 180 would not fit.
        let at = t0 + Duration::from_secs(400);
        assert_eq!(g.admit("3.3.3.3", dental(), at), Err(Denied::BudgetSpent));
        assert!(
            g.admit("3.3.3.3", dental(), t0 + DAY + Duration::from_secs(400))
                .is_ok()
        );
    }

    #[test]
    fn a_call_id_works_once_and_only_for_a_minute() {
        let g = guard(DemoLimits::default());
        let t0 = Instant::now();
        let id = g.admit("1.1.1.1", dental(), t0).unwrap();
        assert!(g.begin("not-an-id", t0).is_none());
        let call = g.begin(&id, t0 + Duration::from_secs(5)).unwrap();
        assert_eq!(call.role.id, "dental");
        assert!(g.begin(&id, t0 + Duration::from_secs(6)).is_none());

        let late = g.admit("2.2.2.2", dental(), t0).unwrap();
        assert!(g.begin(&late, t0 + TOKEN_TTL).is_none());
    }

    #[test]
    fn dropping_a_call_counts_it_once() {
        let g = guard(DemoLimits::default());
        let t0 = Instant::now();
        let id = g.admit("1.1.1.1", dental(), t0).unwrap();
        let call = g.begin(&id, t0).unwrap();
        call.finish();
        call.finish();
        drop(call);
        let s = g.state.lock().unwrap();
        assert_eq!(s.active, 0);
        assert_eq!(s.used.len(), 1);
    }

    #[test]
    fn only_listed_origins_may_use_the_demo() {
        let g = guard(DemoLimits::default());
        assert!(g.origin_allowed(Some("https://example.test")));
        assert!(g.origin_allowed(Some("https://EXAMPLE.test/")));
        assert!(!g.origin_allowed(Some("https://example.test.evil.com")));
        assert!(!g.origin_allowed(Some("http://example.test")));
        assert!(!g.origin_allowed(None));
    }

    #[test]
    fn the_visitor_address_is_the_one_our_proxy_saw() {
        let peer: IpAddr = "10.0.0.7".parse().unwrap();
        let mut h = HeaderMap::new();
        assert_eq!(client_ip(&h, peer, 1), peer);
        // The client claims to be 9.9.9.9; the proxy appended what it saw.
        h.insert("x-forwarded-for", "9.9.9.9, 203.0.113.5".parse().unwrap());
        assert_eq!(client_ip(&h, peer, 1).to_string(), "203.0.113.5");
        assert_eq!(client_ip(&h, peer, 2).to_string(), "9.9.9.9");
        assert_eq!(client_ip(&h, peer, 3), peer);
        assert_eq!(client_ip(&h, peer, 0), peer);
        h.insert("x-forwarded-for", "garbage".parse().unwrap());
        assert_eq!(client_ip(&h, peer, 1), peer);
    }

    #[test]
    fn ipv6_addresses_are_limited_by_prefix() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(ip_key(a), ip_key(b));
        assert_ne!(ip_key(a), ip_key(c));
        assert_eq!(ip_key("::ffff:1.2.3.4".parse().unwrap()), "1.2.3.4");
        assert_eq!(ip_key("1.2.3.4".parse().unwrap()), "1.2.3.4");
    }

    fn call(role_id: &str) -> DemoCall {
        let g = guard(DemoLimits::default());
        let now = Instant::now();
        let id = g.admit("1.1.1.1", role(role_id).unwrap(), now).unwrap();
        g.begin(&id, now).unwrap()
    }

    // 2026-06-08 is a Monday.
    fn monday() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 6, 8).unwrap()
    }

    #[test]
    fn a_dental_appointment_can_be_booked_once() {
        let c = call("dental");
        let open = c.run_tool_on(
            monday(),
            "check_availability",
            &json!({ "date": "2026-06-09" }),
        );
        let first = open["open"][0].as_str().unwrap().to_string();
        assert_eq!(open["date"], "Tuesday, June 9");

        let args = json!({ "date": "2026-06-09", "time": first, "patient_name": "Ana Lopez", "reason": "cleaning" });
        let booked = c.run_tool_on(monday(), "book_appointment", &args);
        assert_eq!(booked["booked"], true, "{booked}");
        assert_eq!(booked["confirmation_code"].as_str().unwrap().len(), 6);

        // The time is gone now, for the rest of this call.
        let again = c.run_tool_on(monday(), "book_appointment", &args);
        assert_eq!(again["booked"], false);
        let open = c.run_tool_on(
            monday(),
            "check_availability",
            &json!({ "date": "2026-06-09" }),
        );
        assert!(!open["open"].as_array().unwrap().contains(&json!(first)));
    }

    #[test]
    fn closed_days_and_bad_dates_are_explained_to_the_model() {
        let c = call("dental");
        let sat = c.run_tool_on(
            monday(),
            "check_availability",
            &json!({ "date": "2026-06-13" }),
        );
        assert!(sat["open"].as_array().unwrap().is_empty());
        for bad in ["next Tuesday", "2026-06-01", "2027-06-01", ""] {
            let r = c.run_tool_on(monday(), "check_availability", &json!({ "date": bad }));
            assert!(r["error"].is_string(), "{bad}: {r}");
        }
        let r = c.run_tool_on(
            monday(),
            "book_appointment",
            &json!({ "date": "2026-06-09", "time": "3:00 AM", "patient_name": "Ana", "reason": "x" }),
        );
        assert_eq!(r["booked"], false);
        let r = c.run_tool_on(
            monday(),
            "book_appointment",
            &json!({ "date": "2026-06-09", "time": "9:30 AM", "patient_name": " ", "reason": "x" }),
        );
        assert_eq!(r["booked"], false);
    }

    #[test]
    fn plumbing_visits_are_booked_in_windows() {
        let c = call("plumbing");
        let open = c.run_tool_on(
            monday(),
            "check_visit_windows",
            &json!({ "date": "2026-06-08" }),
        );
        let window = open["open"][0].as_str().unwrap();
        assert!(window.contains(" to "), "{window}");
        let start = window.split(" to ").next().unwrap();
        let booked = c.run_tool_on(
            monday(),
            "book_visit",
            &json!({ "date": "2026-06-08", "window_start": start, "customer_name": "Lee", "address": "1 Oak St", "phone": "555-0100", "problem": "leak" }),
        );
        assert_eq!(booked["booked"], true, "{booked}");
        assert_eq!(booked["time"], window);
        let sun = c.run_tool_on(
            monday(),
            "check_visit_windows",
            &json!({ "date": "2026-06-14" }),
        );
        assert!(sun["open"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_mechanic_visit_is_booked_in_windows_with_the_vehicle() {
        let c = call("mechanic");
        let tools = c.role.tools();
        assert!(
            tools[1].input_schema["required"]
                .as_array()
                .unwrap()
                .contains(&json!("vehicle"))
        );
        let open = c.run_tool_on(
            monday(),
            "check_visit_windows",
            &json!({ "date": "2026-06-08" }),
        );
        let window = open["open"][0].as_str().unwrap();
        assert!(window.contains(" to "), "{window}");
        let start = window.split(" to ").next().unwrap();
        let booked = c.run_tool_on(
            monday(),
            "book_visit",
            &json!({ "date": "2026-06-08", "window_start": start, "customer_name": "Lee", "address": "1 Oak St", "phone": "555-0100", "vehicle": "2015 Honda Civic", "problem": "won't start" }),
        );
        assert_eq!(booked["booked"], true, "{booked}");
        assert_eq!(booked["time"], window);
        let sun = c.run_tool_on(
            monday(),
            "check_visit_windows",
            &json!({ "date": "2026-06-14" }),
        );
        assert!(sun["open"].as_array().unwrap().is_empty());
    }

    #[test]
    fn a_full_restaurant_time_comes_with_alternatives() {
        let c = call("restaurant");
        let day = "2026-06-10";
        let mut free = None;
        let mut full = None;
        for i in 0..10u32 {
            let time = format!("{}:{:02} PM", 5 + i / 2, (i % 2) * 30);
            let r = c.run_tool_on(
                monday(),
                "check_table",
                &json!({ "date": day, "time": time, "party_size": 2 }),
            );
            if r["available"] == true {
                free.get_or_insert(time);
            } else {
                assert!(
                    !r["nearest_free_times"].as_array().unwrap().is_empty(),
                    "{r}"
                );
                full.get_or_insert(time);
            }
        }
        let (free, full) = (free.expect("a free time"), full.expect("a full time"));
        let args =
            |time: &str| json!({ "date": day, "time": time, "party_size": 2, "name": "Kim" });
        assert_eq!(
            c.run_tool_on(monday(), "reserve_table", &args(&full))["booked"],
            false
        );
        assert_eq!(
            c.run_tool_on(monday(), "reserve_table", &args(&free))["booked"],
            true
        );

        let big = c.run_tool_on(
            monday(),
            "check_table",
            &json!({ "date": day, "time": "7:00 PM", "party_size": 12 }),
        );
        assert_eq!(big["available"], false);
        assert!(big["nearest_free_times"].is_null());
    }

    #[test]
    fn times_parse_the_ways_a_model_writes_them() {
        let t = |h, m| NaiveTime::from_hms_opt(h, m, 0);
        assert_eq!(parse_time(&json!("9:30 AM")), t(9, 30));
        assert_eq!(parse_time(&json!("9:30am")), t(9, 30));
        assert_eq!(parse_time(&json!("7 PM")), t(19, 0));
        assert_eq!(parse_time(&json!("7:00 p.m.")), t(19, 0));
        assert_eq!(parse_time(&json!("17:00")), t(17, 0));
        assert_eq!(parse_time(&json!("soon")), None);
        assert_eq!(parse_time(&json!(7)), None);
    }

    #[test]
    fn every_role_has_a_scenario_with_tools_and_a_greeting() {
        for r in ROLES {
            let s = r.session();
            assert!(s.system_prompt.contains(r.business));
            assert!(s.system_prompt.contains("demonstration call"));
            assert_eq!(s.greeting.as_deref(), Some(r.greeting));
            assert_eq!(s.tools.len(), 2, "{}", r.id);
            assert!(
                s.llm_tools()
                    .iter()
                    .all(|t| t.input_schema["required"].is_array())
            );
            // Every weekday has something to offer.
            assert!(!r.open_times(monday(), 2).is_empty(), "{}", r.id);
        }
        assert!(role("nope").is_none());
    }
}
