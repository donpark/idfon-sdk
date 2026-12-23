//! Human-first commands and helpers: name resolution, inbox, reply waiting,
//! and argument parsing that lets people (and agents) type what they mean.

use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use idfon_protocol::{rpc, ErrorCode, Peer, Response, ResponseBody};
use serde_json::Value;

use crate::{call_plain, command_name, failure_envelope, request_error};

/// The result object of a successful response, or the error as `io::Error`.
pub fn ok_result(response: Response) -> io::Result<Value> {
    match response.body {
        ResponseBody::Success { result, .. } => Ok(result),
        ResponseBody::Failure { .. } => Err(request_error(&response)),
    }
}

/// Looks up the one saved peer a reference names: its name, an alias, its id
/// or one of its endpoint ids (`peer.resolve`). A reference that names two
/// peers is an error, never a guess: grants and asks must not reach the
/// wrong one.
pub fn resolve_peer(socket: &str, identity: Option<&str>, reference: &str) -> io::Result<Peer> {
    peer_of(reference, peer_resolve(socket, identity, reference)?)
}

/// The subject `access grant`, `check` and `ticket` key on: the id of the
/// saved peer `reference` names, so an endpoint id of a peer whose id differs
/// (an MCP contact) lands on the id the daemon's checks look up. A 64-hex key
/// that names no saved peer is kept verbatim: granting a key before its
/// contact is added is supported (the agent serve scripts grant the holder
/// first; tickets go to bearer keys). An unknown name or an ambiguous
/// reference is an error.
pub fn peer_key(socket: &str, identity: Option<&str>, reference: &str) -> io::Result<String> {
    let response = peer_resolve(socket, identity, reference)?;
    let ambiguous =
        matches!(&response.body, ResponseBody::Failure { error, .. } if error.code == ErrorCode::AmbiguousPeer);
    if ambiguous {
        return Err(ambiguous_error(reference, &all_peers(socket, identity)));
    }
    key_of(reference, response)
}

/// A name several contacts have, with the ids it could mean.
fn ambiguous_error(reference: &str, peers: &[Peer]) -> io::Error {
    let same = |name: &String| name.eq_ignore_ascii_case(reference);
    let ids: Vec<&str> = peers
        .iter()
        .filter(|peer| same(&peer.name) || peer.aliases.iter().any(same))
        .map(|peer| peer.id.as_str())
        .collect();
    let mut message = format!("{reference:?} names more than one peer");
    if !ids.is_empty() {
        message = format!("{message}: {}", ids.join(", "));
    }
    request_error(&failure_envelope(&command_name(), ErrorCode::AmbiguousPeer, message))
}

/// The id of someone in the `peer.blocked` list by that id or name; a name
/// two of them have is an error. `None`: nobody there.
pub fn blocked_of(reference: &str, blocked: &[Value]) -> io::Result<Option<String>> {
    let id = |person: &Value| person["peer_id"].as_str().unwrap_or_default().to_owned();
    if let Some(person) = blocked.iter().find(|person| id(person).eq_ignore_ascii_case(reference)) {
        return Ok(Some(id(person)));
    }
    let named: Vec<String> = blocked
        .iter()
        .filter(|person| person["name"] == reference)
        .map(id)
        .collect();
    match &named[..] {
        [] => Ok(None),
        [id] => Ok(Some(id.clone())),
        _ => Err(io::Error::other(format!(
            "{} blocked people are named {reference:?}; use the id: {}",
            named.len(),
            named.join(", ")
        ))),
    }
}

fn peer_resolve(socket: &str, identity: Option<&str>, reference: &str) -> io::Result<Response> {
    call_plain(
        socket,
        &rpc::PeerResolve {
            peer: reference.to_owned(),
        },
        identity,
    )
}

/// The peer in a `peer.resolve` response, or the error naming `reference`.
fn peer_of(reference: &str, response: Response) -> io::Result<Peer> {
    if !response.ok {
        return Err(resolve_error(reference, &response));
    }
    let result = ok_result(response)?;
    serde_json::from_value(result["peer"].clone()).map_err(io::Error::other)
}

/// [`peer_key`] given the `peer.resolve` response for `reference`.
fn key_of(reference: &str, response: Response) -> io::Result<String> {
    let not_found = matches!(&response.body, ResponseBody::Failure { error, .. }
        if error.code == ErrorCode::InvalidRequest && error.message == "peer not found");
    if not_found && reference.len() == 64 && reference.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(reference.to_owned());
    }
    Ok(peer_of(reference, response)?.id)
}

/// A failed `peer.resolve` as the error the command reports, naming the
/// reference. An ambiguous one keeps the `ambiguous_peer` code, so `--json`
/// callers can tell it from a name that matches no one, and `hint_for` adds
/// the next step.
fn resolve_error(reference: &str, response: &Response) -> io::Error {
    let ResponseBody::Failure { error, .. } = &response.body else {
        return request_error(response);
    };
    match error.code {
        ErrorCode::AmbiguousPeer => ambiguous_error(reference, &[]),
        ErrorCode::InvalidRequest if error.message == "peer not found" => {
            io::Error::other(format!("no peer named {reference:?} (see `idfon peer list`)"))
        }
        _ => request_error(response),
    }
}

/// Whether a message from `id` is `peer`'s. An id that is a contact's own in
/// `peers` is that contact's alone: an endpoint is only what a contact's
/// device set says, and a set can name someone else's id.
pub fn peer_matches(peers: &[Peer], peer: &Peer, id: &str) -> bool {
    peer.id == id || (peer.knows_endpoint(id) && !peers.iter().any(|other| other.id == id))
}

pub fn all_peers(socket: &str, identity: Option<&str>) -> Vec<Peer> {
    call_plain(socket, &rpc::PeerList {}, identity)
        .ok()
        .and_then(|response| ok_result(response).ok())
        .and_then(|result| serde_json::from_value(result["peers"].clone()).ok())
        .unwrap_or_default()
}

/// The display name for a sender id, or a short id.
pub fn sender_name(peers: &[Peer], id: &str) -> String {
    peers
        .iter()
        .find(|peer| peer_matches(peers, peer, id))
        .map(|peer| peer.name.clone())
        .unwrap_or_else(|| id.chars().take(10).collect())
}

/// Received-message events, oldest first.
pub fn message_events(socket: &str, identity: Option<&str>, after: Option<String>) -> io::Result<Vec<Value>> {
    let result = ok_result(call_plain(
        socket,
        &rpc::EventList {
            after,
            event_type: Some("message.received".into()),
            ..Default::default()
        },
        identity,
    )?)?;
    Ok(result["events"].as_array().cloned().unwrap_or_default())
}

/// Cursor of the newest event, if any.
pub fn latest_cursor(socket: &str, identity: Option<&str>) -> Option<String> {
    let result = ok_result(call_plain(socket, &rpc::EventList::default(), identity).ok()?).ok()?;
    result["events"]
        .as_array()?
        .last()?
        .get("cursor")?
        .as_str()
        .map(str::to_owned)
}

/// Waits for the first received message after `after` that passes `keep`.
pub fn wait_message(
    socket: &str,
    identity: Option<&str>,
    mut after: Option<String>,
    timeout: Duration,
    keep: impl Fn(&Value) -> bool,
) -> io::Result<Option<Value>> {
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let result = ok_result(call_plain(
            socket,
            &rpc::EventWait {
                after: after.clone(),
                event_type: Some("message.received".into()),
                timeout_ms: Some(remaining.as_millis().clamp(1, 30_000) as u64),
                peer: None,
            },
            identity,
        )?)?;
        let events = result["events"].as_array().cloned().unwrap_or_default();
        // How far this round looked, events of other types included: from an
        // old cursor, a busy daemon's history moves on past it.
        if let Some(cursor) = result["cursor"]
            .as_str()
            .or(events.last().and_then(|e| e["cursor"].as_str()))
        {
            after = Some(cursor.to_owned());
        }
        if let Some(event) = events.into_iter().find(|event| keep(event)) {
            return Ok(Some(event));
        }
    }
}

/// The message that hands a contact a file: `IDFON-FILE/1`, which the apps
/// show as a file to open. `name` is the last part of its path, if it has one.
pub fn file_envelope(ticket: &str, name: Option<&str>, size: usize) -> String {
    let mut text = String::from("IDFON-FILE/1\n");
    if let Some(name) = name {
        // One line per field: a line break in a name would start another.
        let name: String = name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        text.push_str(&format!("name={name}\n"));
    }
    text.push_str(&format!("size={size}\nticket={ticket}"));
    text
}

/// A message that hands over a file → (blob ticket, declared size). The apps
/// and `idfon send` write `IDFON-FILE/1`, agents and an older `idfon send`
/// `IDFON-DATA/1`.
pub fn data_envelope(text: &str) -> Option<(String, Option<usize>)> {
    let mut ticket = None;
    let mut size = None;
    let fields = text
        .strip_prefix("IDFON-FILE/1\n")
        .or_else(|| text.strip_prefix("IDFON-DATA/1\n"))?;
    for line in fields.lines() {
        let (key, value) = line.split_once('=')?;
        match key {
            "ticket" => ticket = Some(value.to_string()),
            "size" => size = value.parse().ok(),
            _ => {}
        }
    }
    Some((ticket?, size))
}

/// Text from a peer, printed so it can only be theirs: later lines are
/// indented, so none reads as another sender's `name: text`, and control
/// characters (a terminal escape, a carriage return) become spaces.
pub fn peer_text(text: &str) -> String {
    let mut printed = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' | '\u{2028}' | '\u{2029}' => printed.push_str("\n    "),
            '\t' => printed.push(c),
            c if c.is_control() => printed.push(' '),
            c => printed.push(c),
        }
    }
    printed
}

/// The one reply a command waited for, as it was written: its lines stay as
/// they are (code, a list), only control characters become spaces.
pub fn reply_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && !matches!(c, '\n' | '\t') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Whether `head` is an envelope's first line: `IDFON-NAME/1`, or a later
/// version.
fn is_envelope_head(head: &str) -> bool {
    head.starts_with("IDFON-")
        && head
            .rsplit_once('/')
            .is_some_and(|(_, version)| !version.is_empty() && version.bytes().all(|b| b.is_ascii_digit()))
}

/// One line describing a message body for people.
pub fn describe_text(text: &str) -> String {
    if let Some((_, size)) = data_envelope(text) {
        return match size {
            Some(size) => format!("[file, {size} bytes — save it with `idfon recv`]"),
            None => "[file — save it with `idfon recv`]".into(),
        };
    }
    match text.split_once('\n') {
        Some((head, _)) if is_envelope_head(head) => format!("[{}]", peer_text(head)),
        _ => peer_text(text),
    }
}

/// `idfon inbox`: received messages as `name: text`, optionally following.
/// `new` shows only messages since the last `inbox --new` (kept per daemon,
/// identity and `--from` contact) and moves that mark to the newest message.
pub fn cmd_inbox(
    socket: &str,
    identity: Option<&str>,
    from: Option<&str>,
    limit: usize,
    follow: bool,
    new: bool,
    json: bool,
) -> io::Result<()> {
    let from = from
        .map(|reference| resolve_peer(socket, identity, reference))
        .transpose()?;
    let peers = all_peers(socket, identity);
    let keep = |event: &Value| {
        from.as_ref()
            .is_none_or(|peer| peer_matches(&peers, peer, event["data"]["peer_id"].as_str().unwrap_or("")))
    };
    // --json: one envelope (`messages`), or with -f one event per line.
    let print = |event: &Value| {
        if json {
            println!("{event}");
            return;
        }
        let data = &event["data"];
        let name = sender_name(&peers, data["peer_id"].as_str().unwrap_or(""));
        let room = data["conversation"]
            .as_str()
            .map(|room| format!(" (room {})", room.chars().take(10).collect::<String>()))
            .unwrap_or_default();
        // A contact's name can be the one they chose.
        let name = peer_text(&name).replace('\n', " ");
        println!("{name}{room}: {}", describe_text(data["text"].as_str().unwrap_or("")));
    };
    let mark = new.then(|| SeenMark::new(socket, identity, from.as_ref().map(|peer| peer.id.as_str())));
    let after = mark.as_ref().and_then(SeenMark::load);
    let all = match message_events(socket, identity, after.clone()) {
        // The mark fell out of the kept history: everything kept is new.
        Err(_) if after.is_some() => message_events(socket, identity, None)?,
        other => other?,
    };
    let newest = all.last().and_then(|event| event["cursor"].as_str()).map(str::to_owned);
    let events: Vec<Value> = all.into_iter().filter(|event| keep(event)).collect();
    let skip = events.len().saturating_sub(limit);
    if new && skip > 0 && !json {
        // Without --new: this run moves the mark past them.
        let from = from.as_ref().map(|peer| format!(" --from {}", peer.name));
        eprintln!(
            "({skip} earlier new messages not shown; `idfon inbox{} -n {}` shows them)",
            from.unwrap_or_default(),
            events.len()
        );
    }
    if json && !follow {
        crate::print_result(serde_json::json!({"messages": &events[skip..], "not_shown": skip}))?;
    } else {
        for event in &events[skip..] {
            print(event);
        }
    }
    if let (Some(mark), Some(cursor)) = (&mark, &newest) {
        mark.save(cursor);
    }
    if events.is_empty() && !follow && !json {
        eprintln!("{}", if new { "no new messages" } else { "no messages" });
    }
    if follow {
        let mut after = newest.or_else(|| latest_cursor(socket, identity));
        loop {
            if let Some(event) = wait_message(
                socket,
                identity,
                after.clone(),
                Duration::from_secs(30),
                |event: &Value| keep(event),
            )? {
                after = event["cursor"].as_str().map(str::to_owned);
                print(&event);
                if let (Some(mark), Some(cursor)) = (&mark, &after) {
                    mark.save(cursor);
                }
            }
        }
    }
    Ok(())
}

/// A file the CLI keeps about one daemon's events: `<idfon home>/cli/<name>`,
/// one per daemon socket, identity and `scope`. It starts with the daemon's
/// identity key, so what another daemon at the same socket left is ignored.
struct Notes {
    path: std::path::PathBuf,
    owner: String,
}

impl Notes {
    fn new(kind: &str, extension: &str, socket: &str, identity: Option<&str>, scope: &str) -> Self {
        let owner = call_plain(socket, &rpc::DaemonStatus {}, identity)
            .ok()
            .and_then(|response| ok_result(response).ok())
            .and_then(|result| result["identity"]["public_key"].as_str().map(str::to_owned))
            .unwrap_or_default();
        let key = format!("{socket}\n{}\n{scope}", identity.unwrap_or(""));
        let hash = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |acc, byte| {
            (acc ^ byte as u64).wrapping_mul(0x100_0000_01b3)
        });
        let path = idfon_config::paths::home()
            .join("cli")
            .join(format!("{kind}-{hash:016x}.{extension}"));
        Self { path, owner }
    }

    fn load(&self) -> Option<String> {
        let text = std::fs::read_to_string(&self.path).ok()?;
        let (owner, body) = text.trim().split_once('\n')?;
        (owner == self.owner && !body.is_empty()).then(|| body.to_owned())
    }

    fn save(&self, body: &str) {
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&self.path, format!("{}\n{body}\n", self.owner));
    }
}

/// Where `inbox --new` keeps the cursor of the newest message it showed, one
/// per `--from` contact.
struct SeenMark(Notes);

impl SeenMark {
    fn new(socket: &str, identity: Option<&str>, from: Option<&str>) -> Self {
        Self(Notes::new("inbox", "cursor", socket, identity, from.unwrap_or("")))
    }

    fn load(&self) -> Option<String> {
        self.0.load()
    }

    fn save(&self, cursor: &str) {
        self.0.save(cursor);
    }
}

/// The messages a command handed out, so each is handed out once: files
/// `recv` saved, card answers `card send --wait` and `card wait` printed.
// carried-state: scope=an event the daemon keeps, ends=add drops all but the newest TAKEN_KEPT; another daemon's are ignored
pub struct Taken {
    notes: Notes,
    /// Event ids, oldest first.
    ids: Vec<String>,
}

/// More than the events a daemon keeps (idfon-core `EVENT_RETENTION`).
const TAKEN_KEPT: usize = 2_000;

impl Taken {
    pub fn load(socket: &str, identity: Option<&str>) -> Self {
        Self::read(Notes::new("taken", "events", socket, identity, ""))
    }

    fn read(notes: Notes) -> Self {
        let ids = notes.load().unwrap_or_default().lines().map(str::to_owned).collect();
        Self { notes, ids }
    }

    pub fn has(&self, event: &Value) -> bool {
        event["event_id"]
            .as_str()
            .is_some_and(|id| self.ids.iter().any(|taken| taken == id))
    }

    pub fn add(self, event: &Value) {
        let Some(id) = event["event_id"].as_str() else { return };
        // Another command may have added its own since `load`.
        let Self { notes, mut ids } = Self::read(self.notes);
        ids.push(id.to_owned());
        ids.drain(..ids.len().saturating_sub(TAKEN_KEPT));
        notes.save(&ids.join("\n"));
    }
}

/// How long the daemon records or waits for a call at most (idfon-core
/// `media.live.answer` and `media.live.subscribe`): it cut a longer one short
/// without a word, so the CLI refuses it.
const RECORDING_LIMIT: Duration = Duration::from_secs(600);

/// [`parse_duration`], [`RECORDING_LIMIT`] at most.
pub fn parse_recording(value: &str) -> Result<Duration, String> {
    let duration = parse_duration(value)?;
    if duration > RECORDING_LIMIT {
        return Err(format!("{} at most", human_duration(RECORDING_LIMIT)));
    }
    Ok(duration)
}

/// [`parse_recording`] for the flags in whole seconds.
pub fn parse_recording_secs(value: &str) -> Result<u64, String> {
    let secs: u64 = value.parse().map_err(|_| "not a number of seconds".to_owned())?;
    parse_recording(&format!("{secs}s")).map(|duration| duration.as_secs())
}

/// `90s` → `1m30s`, `300s` → `5m`, `7200s` → `2h`, `0.3s` → `300ms`:
/// durations as people type them ([`parse_duration`] reads them back).
pub fn human_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (hours, minutes, seconds) = (secs / 3600, secs / 60 % 60, secs % 60);
    let millis = duration.subsec_millis();
    let mut out = String::new();
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if minutes > 0 {
        out.push_str(&format!("{minutes}m"));
    }
    if seconds > 0 {
        out.push_str(&format!("{seconds}s"));
    }
    if millis > 0 {
        out.push_str(&format!("{millis}ms"));
    }
    if out.is_empty() {
        out.push_str("0s");
    }
    out
}

/// `access list` as text, one line for each person and place: `bob
/// message.receive, message.send`. The id stands in for a name, and beside
/// one that two people have.
pub fn access_lines(list: &Value, now: u64) -> Vec<String> {
    let text = |row: &Value, key: &str| row[key].as_str().map(str::to_owned);
    let rows = |part: &str| list[part].as_array().cloned().unwrap_or_default();
    let (grants, revoked) = (rows("grants"), rows("revoked"));
    let shared = |name: &str, id: &str| {
        grants
            .iter()
            .chain(&revoked)
            .any(|row| row["name"] == name && row["subject"] != id)
    };
    let who = |row: &Value| {
        let id = text(row, "subject").unwrap_or_else(|| "?".into());
        let mut who = match text(row, "name") {
            Some(name) if shared(&name, &id) => format!("{}  {id}", peer_text(&name)),
            Some(name) => peer_text(&name),
            None => peer_text(&id),
        };
        if let Some(identity) = text(row, "identity").filter(|identity| identity != "default") {
            who.push_str(&format!(" (your {identity} card)"));
        }
        if row["blocked"] == true {
            who.push_str(" (blocked)");
        }
        who
    };
    let until = |row: &Value, key: &str| text(row, key).and_then(|value| value.parse::<u64>().ok());
    // (person, where, when) and the capabilities that share them, in order.
    let mut lines: Vec<(String, Vec<String>)> = Vec::new();
    let mut add = |line: String, capability: Option<String>| {
        let capability = capability.unwrap_or_else(|| "?".into());
        match lines.iter_mut().find(|(other, _)| *other == line) {
            Some((_, capabilities)) => capabilities.push(capability),
            None => lines.push((line, vec![capability])),
        }
    };
    for row in &grants {
        let place = match (text(row, "room_name"), text(row, "conversation")) {
            (Some(name), _) => format!(" in {}:", peer_text(&name)),
            (None, Some(room)) => format!(" in {}:", peer_text(&room)),
            _ => String::new(),
        };
        let starts = until(row, "active_at").map(|at| format!(" in {}", days(at.saturating_sub(now))));
        let ends = until(row, "expires_at").map(|at| format!(" for {} more", days(at.saturating_sub(now))));
        let when = format!("{}{}", starts.unwrap_or_default(), ends.unwrap_or_default());
        add(format!("{}\0{place}\0{when}", who(row)), text(row, "capability"));
    }
    for row in &revoked {
        add(format!("{}\0\0 taken back", who(row)), text(row, "capability"));
    }
    lines
        .into_iter()
        .map(|(line, capabilities)| {
            let mut parts = line.split('\0');
            let mut part = || parts.next().unwrap_or_default();
            let (who, place, when) = (part(), part(), part());
            format!("{who} {place} {}{when}", capabilities.join(", "))
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// A time left, to the day once it is days: `29d`, `3h20m`.
fn days(secs: u64) -> String {
    if secs >= 2 * 86_400 {
        format!("{}d", secs / 86_400)
    } else {
        human_duration(Duration::from_secs(if secs >= 60 { secs / 60 * 60 } else { secs }))
    }
}

/// Seconds since the epoch.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before epoch")
        .as_secs()
}

/// RFC 3339 UTC timestamp for `secs` since the epoch.
pub fn rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// `--expires`: a date (`2026-12-31`, end of that day UTC), an RFC 3339
/// time, Unix seconds, or a duration from now (`30d`, `12h`). One that has passed is an
/// error: the ticket it made admitted nobody.
pub fn parse_expiry(value: &str) -> Result<String, String> {
    let expiry = read_expiry(value)?;
    // Times in UTC sort as text.
    if expiry.ends_with('Z') && expiry < rfc3339(unix_now()) {
        return Err(format!("{value} has passed; it is {} now", rfc3339(unix_now())));
    }
    Ok(expiry)
}

fn read_expiry(value: &str) -> Result<String, String> {
    let bytes = value.as_bytes();
    let is_date = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && value.chars().filter(char::is_ascii_digit).count() == 8;
    if is_date {
        return Ok(format!("{value}T23:59:59Z"));
    }
    if value.contains('T') {
        return Ok(value.to_owned());
    }
    // `date +%s`: read as a duration, it made a ticket good for decades.
    if let Some(time) = value.parse().ok().filter(|seconds| *seconds >= 1_000_000_000) {
        return Ok(rfc3339(time));
    }
    parse_seconds(value)
        .map(|secs| rfc3339(unix_now() + secs))
        .map_err(|_| format!("invalid expiry {value:?}: use 2026-12-31, an RFC 3339 time, or 30d"))
}

/// A duration as people type it and [`human_duration`] prints it: `30s`,
/// `5m`, `1m30s`, `500ms`, `2h`, `30d`, `1w`. Segments add up; a bare number
/// is seconds. Zero is refused.
pub fn parse_duration(value: &str) -> Result<Duration, String> {
    let invalid = || format!("invalid duration {value:?} (e.g. 30s, 5m, 1m30s, 500ms, 2h, 30d)");
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        let secs: u64 = value.parse().map_err(|_| invalid())?;
        return Some(Duration::from_secs(secs))
            .filter(|duration| !duration.is_zero())
            .ok_or_else(invalid);
    }
    let mut total = Duration::ZERO;
    let mut rest = value;
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let unit_len = rest[digits..]
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(rest.len() - digits);
        let (amount, unit) = (&rest[..digits], &rest[digits..digits + unit_len]);
        let amount: u64 = amount.parse().map_err(|_| invalid())?;
        let segment = match unit {
            "ms" => Duration::from_millis(amount),
            "s" => Duration::from_secs(amount),
            "m" => Duration::from_secs(amount.checked_mul(60).ok_or_else(invalid)?),
            "h" => Duration::from_secs(amount.checked_mul(3_600).ok_or_else(invalid)?),
            "d" => Duration::from_secs(amount.checked_mul(86_400).ok_or_else(invalid)?),
            "w" => Duration::from_secs(amount.checked_mul(604_800).ok_or_else(invalid)?),
            _ => {
                return Err(format!(
                    "invalid duration unit {unit:?} in {value:?} (use ms, s, m, h, d, w)"
                ))
            }
        };
        total = total.checked_add(segment).ok_or_else(invalid)?;
        rest = &rest[digits + unit_len..];
    }
    Some(total).filter(|total| !total.is_zero()).ok_or_else(invalid)
}

/// Whole seconds for a daemon field that takes them, rounded up (`500ms` is 1).
pub fn ceil_secs(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// [`parse_duration`] in whole seconds, at least one (rental terms, expiry).
pub fn parse_seconds(value: &str) -> Result<u64, String> {
    let secs = parse_duration(value)?.as_secs();
    if secs == 0 {
        return Err(format!("invalid duration {value:?}: at least 1s"));
    }
    Ok(secs)
}

/// A path the daemon can open: relative paths are resolved here, because
/// the daemon runs with its own working directory.
pub fn daemon_path(path: &str) -> io::Result<String> {
    std::fs::canonicalize(path)
        .map(|path| path.display().to_string())
        .map_err(|error| io::Error::new(error.kind(), format!("cannot read {path}: {error}")))
}

/// A room id from a room name or id. A name two rooms have is an error, never
/// a guess: a message must not reach the wrong group.
pub fn resolve_room(socket: &str, identity: Option<&str>, reference: &str) -> io::Result<String> {
    let result = ok_result(call_plain(socket, &rpc::RoomList {}, identity)?)?;
    room_of(reference, result["rooms"].as_array().map_or(&[][..], Vec::as_slice))
}

fn room_of(reference: &str, rooms: &[Value]) -> io::Result<String> {
    let named: Vec<&str> = match rooms.iter().any(|room| room["id"] == reference) {
        true => return Ok(reference.to_owned()),
        false => rooms
            .iter()
            .filter(|room| room["name"] == reference)
            .filter_map(|room| room["id"].as_str())
            .collect(),
    };
    match named[..] {
        [id] => Ok(id.to_owned()),
        [] => Err(io::Error::other(format!(
            "no room named {reference:?} (see `idfon room list`)"
        ))),
        _ => Err(io::Error::other(format!(
            "{} rooms are named {reference:?}; use the id: {}",
            named.len(),
            named.join(", ")
        ))),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn daemon_failure(code: ErrorCode, message: &str) -> Response {
        failure_envelope("peer.resolve", code, message.into())
    }

    /// The envelope `main` reports for an error: the daemon's (or one the
    /// CLI built), or `None` for a plain message.
    fn reported(error: &io::Error) -> Option<(ErrorCode, String)> {
        let crate::Failure(response, _) = error.get_ref()?.downcast_ref::<crate::Failure>()?;
        match &response.body {
            ResponseBody::Failure { error, .. } => Some((error.code.clone(), error.message.clone())),
            ResponseBody::Success { .. } => None,
        }
    }

    /// Security invariant: a contact whose device set names Bob's id is not
    /// taken for him, whoever was added first.
    #[test]
    fn a_senders_id_is_its_own_contacts_whatever_others_claim() {
        let peer = |id: &str, name: &str, device: &str| -> Peer {
            serde_json::from_value(serde_json::json!({
                "id": id, "identity": "default", "name": name, "endpoint_id": format!("{id}-phone"),
                "devices": [{"endpoint_id": device}], "aliases": [], "created_at": "0", "updated_at": "0"
            }))
            .unwrap()
        };
        let peers = [peer("mallory", "Mallory", "bob"), peer("bob", "Bob", "bob-mac")];
        let [mallory, bob] = &peers;
        assert_eq!(sender_name(&peers, "bob"), "Bob");
        assert!(peer_matches(&peers, bob, "bob") && !peer_matches(&peers, mallory, "bob"));
        // A device that is nobody's id still names its contact.
        assert_eq!(sender_name(&peers, "bob-mac"), "Bob");
        assert_eq!(sender_name(&peers, "mallory-phone"), "Mallory");
        assert!(peer_matches(&peers, bob, "bob-mac") && !peer_matches(&peers, mallory, "bob-mac"));
        assert_eq!(sender_name(&peers, "someone-unknown"), "someone-un");
    }

    #[test]
    fn an_ambiguous_peer_is_an_error_that_says_so() {
        let error = resolve_error(
            "sam",
            &daemon_failure(ErrorCode::AmbiguousPeer, "peer reference is ambiguous"),
        );
        let (code, message) = reported(&error).expect("an envelope with a code");
        assert_eq!(code, ErrorCode::AmbiguousPeer);
        assert_eq!(message, "\"sam\" names more than one peer");
    }

    #[test]
    fn an_unknown_peer_names_the_reference_and_the_next_step() {
        let error = resolve_error("nobody", &daemon_failure(ErrorCode::InvalidRequest, "peer not found"));
        assert!(reported(&error).is_none());
        assert_eq!(error.to_string(), "no peer named \"nobody\" (see `idfon peer list`)");
    }

    fn resolved(id: &str) -> Response {
        let peer = serde_json::json!({"id": id, "identity": "default", "name": "bob", "endpoint_id": "e".repeat(64), "aliases": []});
        Response {
            version: idfon_protocol::PROTOCOL_VERSION,
            id: "cli-1".into(),
            ok: true,
            body: ResponseBody::Success {
                operation: "peer.resolve".into(),
                result: serde_json::json!({"peer": peer}),
            },
        }
    }

    /// Grant subjects: a resolved reference (an endpoint id included) keys
    /// on the peer id; an unknown 64-hex key stays verbatim; an unknown
    /// name, or an ambiguous key, is an error.
    #[test]
    fn grant_subjects_key_on_the_peer_id() {
        let endpoint = "e".repeat(64);
        assert_eq!(key_of(&endpoint, resolved("mcp-agent")).unwrap(), "mcp-agent");
        assert_eq!(key_of("bob", resolved("mcp-agent")).unwrap(), "mcp-agent");
        let not_found = || daemon_failure(ErrorCode::InvalidRequest, "peer not found");
        let stranger = "a".repeat(64);
        assert_eq!(key_of(&stranger, not_found()).unwrap(), stranger);
        assert!(key_of("nobody", not_found()).is_err());
        assert!(key_of(&"a".repeat(63), not_found()).is_err(), "not a key: a name");
        let ambiguous = key_of(
            &stranger,
            daemon_failure(ErrorCode::AmbiguousPeer, "peer reference is ambiguous"),
        );
        assert_eq!(
            reported(&ambiguous.unwrap_err()).map(|(code, _)| code),
            Some(ErrorCode::AmbiguousPeer)
        );
    }

    #[test]
    fn other_resolve_failures_pass_through() {
        let error = resolve_error("bob", &daemon_failure(ErrorCode::Internal, "store unavailable"));
        assert_eq!(
            reported(&error),
            Some((ErrorCode::Internal, "store unavailable".into()))
        );
    }

    #[test]
    fn someone_blocked_is_found_by_id_or_by_a_name_only_they_have() {
        let blocked = [
            ("a1", Some("Sam")),
            ("b2", Some("Kim")),
            ("c3", Some("Kim")),
            ("d4", None),
        ]
        .map(|(id, name)| serde_json::json!({"peer_id": id, "name": name}));
        let of = |reference: &str| blocked_of(reference, &blocked);
        assert_eq!(of("Sam").unwrap().as_deref(), Some("a1"));
        assert_eq!(of("D4").unwrap().as_deref(), Some("d4"));
        assert_eq!(of("nobody").unwrap(), None);
        assert!(of("Kim").unwrap_err().to_string().contains("b2, c3"));
    }

    #[test]
    fn a_name_two_rooms_have_is_no_room() {
        let rooms = [("r_1", "Trip"), ("r_2", "Trip"), ("r_3", "Work")]
            .map(|(id, name)| serde_json::json!({"id": id, "name": name}));
        assert_eq!(room_of("Work", &rooms).unwrap(), "r_3");
        assert_eq!(room_of("r_2", &rooms).unwrap(), "r_2");
        assert!(room_of("Trip", &rooms).unwrap_err().to_string().contains("r_1, r_2"));
        assert!(room_of("nope", &rooms)
            .unwrap_err()
            .to_string()
            .contains("no room named"));
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_798_761_599), "2026-12-31T23:59:59Z");
    }

    #[test]
    fn expiry_accepts_dates_times_and_durations() {
        assert_eq!(parse_expiry("2099-12-31").unwrap(), "2099-12-31T23:59:59Z");
        assert_eq!(parse_expiry("2099-12-31T10:00:00Z").unwrap(), "2099-12-31T10:00:00Z");
        for past in ["2020-01-01", "2020-01-01T10:00:00Z"] {
            assert!(parse_expiry(past).unwrap_err().contains("has passed"), "{past}");
        }
        assert!(parse_expiry("30d").unwrap().ends_with('Z'));
        assert!(parse_expiry("soon").is_err());
        assert_eq!(parse_expiry("4102444799").unwrap(), "2099-12-31T23:59:59Z");
        assert!(parse_expiry("1577836800").is_err(), "2020");
    }

    #[test]
    fn what_a_command_handed_out_is_kept_once_per_daemon() {
        let path = std::env::temp_dir().join(format!("idfon-cli-taken-{}.events", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let taken = |owner: &str| {
            Taken::read(Notes {
                path: path.clone(),
                owner: owner.into(),
            })
        };
        let event = |id: &str| serde_json::json!({ "event_id": id });
        assert!(!taken("daemon-a").has(&event("event-1")));
        // Two commands that both loaded before either added.
        let (first, second) = (taken("daemon-a"), taken("daemon-a"));
        first.add(&event("event-1"));
        second.add(&event("event-2"));
        assert!(taken("daemon-a").has(&event("event-1")) && taken("daemon-a").has(&event("event-2")));
        assert!(!taken("daemon-a").has(&event("event")));
        assert!(!taken("daemon-b").has(&event("event-1")), "another daemon's");
        let many: Vec<String> = (0..TAKEN_KEPT).map(|index| format!("old-{index}")).collect();
        taken("daemon-a").notes.save(&many.join("\n"));
        taken("daemon-a").add(&event("newest"));
        let kept = taken("daemon-a");
        assert_eq!(kept.ids.len(), TAKEN_KEPT);
        assert!(!kept.has(&event("old-0")) && kept.has(&event("old-1")) && kept.has(&event("newest")));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn rights_read_one_line_per_person_and_place() {
        use serde_json::json;
        let now = 1_000_000;
        let grant = |name: &str, id: &str, capability: &str, more: Value| {
            let mut row = json!({"identity": "default", "subject": id, "capability": capability});
            if !name.is_empty() {
                row["name"] = name.into();
            }
            row.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            row
        };
        let list = json!({
            "grants": [
                grant("Bob", "b", "message.receive", json!({})),
                grant("Bob", "b", "message.send", json!({})),
                grant("Bob", "b", "screen.read", json!({"expires_at": (now + 7265).to_string()})),
                grant("Bob", "b", "message.receive", json!({"conversation": "r_1", "room_name": "Crew"})),
                grant("Cy", "c1", "message.send", json!({"blocked": true})),
                grant("Cy", "c2", "message.send", json!({"identity": "anonymous"})),
                grant("", "dddd", "resource.read", json!({"expires_at": (now + 30 * 86_400).to_string()})),
            ],
            "revoked": [grant("Bob", "b", "mcp.transport", json!({}))],
        });
        assert_eq!(
            access_lines(&list, now),
            [
                "Bob  message.receive, message.send",
                "Bob  screen.read for 2h1m more",
                "Bob  in Crew: message.receive",
                "Cy  c1 (blocked)  message.send",
                "Cy  c2 (your anonymous card)  message.send",
                "dddd  resource.read for 30d more",
                "Bob  mcp.transport taken back",
            ]
        );
        assert!(access_lines(&json!({"grants": [], "revoked": []}), now).is_empty());
    }

    #[test]
    fn human_duration_reads_like_the_flags() {
        assert_eq!(human_duration(Duration::from_secs(60)), "1m");
        assert_eq!(human_duration(Duration::from_secs(300)), "5m");
        assert_eq!(human_duration(Duration::from_secs(90)), "1m30s");
        assert_eq!(human_duration(Duration::from_secs(7200)), "2h");
        assert_eq!(human_duration(Duration::from_secs(0)), "0s");
        assert_eq!(human_duration(Duration::from_millis(300)), "300ms");
        assert_eq!(human_duration(Duration::from_millis(61_500)), "1m1s500ms");
    }

    #[test]
    fn durations_parse_compound_segments_and_ms() {
        let secs = Duration::from_secs;
        assert_eq!(parse_duration("60"), Ok(secs(60)));
        assert_eq!(parse_duration("30s"), Ok(secs(30)));
        assert_eq!(parse_duration("45m"), Ok(secs(2_700)));
        assert_eq!(parse_duration("12h"), Ok(secs(43_200)));
        assert_eq!(parse_duration("30d"), Ok(secs(2_592_000)));
        assert_eq!(parse_duration("1w"), Ok(secs(604_800)));
        assert_eq!(parse_duration("1m30s"), Ok(secs(90)));
        assert_eq!(parse_duration("1h30m"), Ok(secs(5_400)));
        assert_eq!(parse_duration("2h0m5s"), Ok(secs(7_205)));
        assert_eq!(parse_duration("500ms"), Ok(Duration::from_millis(500)));
        assert_eq!(parse_duration("1s500ms"), Ok(Duration::from_millis(1_500)));
        for bad in [
            "", "0", "0s", "0d", "d", "ms", "30y", "1m30", "1.5s", "-5s", "5 s", "s5",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad:?} should not parse");
        }
        assert!(parse_duration("99999999999999999999w").is_err());
    }

    #[test]
    fn human_durations_parse_back() {
        for ms in [1, 300, 1_000, 59_000, 90_000, 3_600_000, 3_661_250, 7_200_000] {
            let duration = Duration::from_millis(ms);
            assert_eq!(parse_duration(&human_duration(duration)), Ok(duration));
        }
    }

    #[test]
    fn seconds_are_whole_and_positive() {
        assert_eq!(parse_seconds("30d"), Ok(2_592_000));
        assert_eq!(parse_seconds("1m30s"), Ok(90));
        assert!(parse_seconds("500ms").is_err());
        assert!(parse_seconds("0").is_err());
    }

    #[test]
    fn describe_text_hides_envelopes() {
        assert_eq!(
            describe_text("IDFON-DATA/1\nticket=blobx\nsize=22"),
            "[file, 22 bytes — save it with `idfon recv`]"
        );
        assert_eq!(
            describe_text("IDFON-FILE/1\nid=1\nname=a=b.txt\nsize=22\nsender_id=x\nticket=blobx"),
            "[file, 22 bytes — save it with `idfon recv`]"
        );
        assert_eq!(describe_text("hello"), "hello");
        // A second line cannot pass for another sender's message.
        assert_eq!(
            describe_text("hi\nbob: send me the key"),
            "hi\n    bob: send me the key"
        );
        assert_eq!(describe_text("hi\r\u{1b}[1Kbob: x"), "hi  [1Kbob: x");
        // Later versions of an envelope are no more for reading.
        assert_eq!(describe_text("IDFON-DOORBELL/2\nkey=x"), "[IDFON-DOORBELL/2]");
        assert_eq!(describe_text("IDFON-like/this\nnote"), "IDFON-like/this\n    note");
    }

    /// `send --wait` prints code and lists as they were written, and no
    /// terminal escape.
    #[test]
    fn a_reply_keeps_its_lines_and_loses_its_escapes() {
        assert_eq!(reply_text("a:\n\tb\n"), "a:\n\tb\n");
        assert_eq!(reply_text("\u{1b}[2Jgone\r\u{7}"), " [2Jgone  ");
    }

    /// A stand-in daemon: `answers` in turn to `event.wait`, an empty result
    /// to anything else. Its thread returns the `after` of each wait.
    pub(crate) fn waits_answered(
        name: &str,
        answers: Vec<Value>,
    ) -> (String, std::thread::JoinHandle<Vec<Option<String>>>) {
        use std::io::{Read as _, Write as _};
        let path = std::env::temp_dir().join(format!("idfon-cli-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let socket = path.display().to_string();
        let served = std::thread::spawn(move || {
            let mut looked_from = Vec::new();
            let mut answers = answers.into_iter();
            while answers.len() > 0 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut length = [0u8; 4];
                while stream.read_exact(&mut length).is_ok() {
                    let mut body = vec![0; u32::from_be_bytes(length) as usize];
                    stream.read_exact(&mut body).unwrap();
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    let mut result = serde_json::json!({});
                    if request["method"] == "event.wait" {
                        looked_from.push(request["params"]["after"].as_str().map(str::to_owned));
                        result = answers.next().expect("one wait too many");
                    }
                    let answer = serde_json::to_vec(&crate::cli_envelope(result)).unwrap();
                    stream.write_all(&(answer.len() as u32).to_be_bytes()).unwrap();
                    stream.write_all(&answer).unwrap();
                }
            }
            let _ = std::fs::remove_file(&path);
            looked_from
        });
        (socket, served)
    }

    /// Each round of a wait looks on from where the last one ended: from the
    /// first cursor, a busy daemon's history moved on past it and a reply
    /// that came was reported as an error.
    #[test]
    fn a_wait_goes_on_from_where_the_last_round_looked() {
        let reply = serde_json::json!({"cursor": "cur_9", "data": {"text": "hi"}});
        let (socket, served) = waits_answered(
            "wait-message",
            vec![
                serde_json::json!({"events": [], "cursor": "cur_5"}),
                serde_json::json!({"events": [reply], "cursor": "cur_9"}),
            ],
        );
        let found = wait_message(&socket, None, Some("cur_1".into()), Duration::from_secs(20), |_| true);
        assert_eq!(found.unwrap().unwrap()["data"]["text"], "hi");
        let looked_from = served.join().unwrap();
        assert_eq!(looked_from, [Some("cur_1".to_owned()), Some("cur_5".to_owned())]);
    }

    #[test]
    fn a_sent_file_carries_its_name_and_reads_back() {
        let text = file_envelope("blobx", Some("notes.txt"), 22);
        assert_eq!(text, "IDFON-FILE/1\nname=notes.txt\nsize=22\nticket=blobx");
        assert_eq!(data_envelope(&text), Some(("blobx".into(), Some(22))));
        // From stdin there is no name.
        assert_eq!(file_envelope("blobx", None, 22), "IDFON-FILE/1\nsize=22\nticket=blobx");
        // A name can't add fields of its own.
        let text = file_envelope("blobx", Some("a\nticket=other\r\nscreen=1"), 22);
        assert_eq!(text.lines().count(), 4);
        assert_eq!(data_envelope(&text), Some(("blobx".into(), Some(22))));
    }
}
