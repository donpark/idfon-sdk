//! Idfon CLI: thin client over the idfond Unix-socket IPC. Argument parsing
//! is clap derive with noun-verb subcommands (`idfon peer add`,
//! `idfon live stop`, ...) that map onto daemon methods (`peer.add`,
//! `media.live.stop`, ...). One or more request/response exchanges per
//! connection, matching the daemon's `read_frame`/`write_frame` loop
//! (`crates/idfond/src/main.rs`).
//!
//! Output contracts the scripts rely on:
//! - `--json` prints exactly one JSON envelope on stdout, the daemon's
//!   `Response` shape (`{version, id, ok, operation, result}`), errors
//!   included (`ok: false`, `error: {code, message, next}`, non-zero exit).
//!   Results the CLI composes use the same shape with `id: "cli"` and the
//!   command as `operation` (`card.send`). Only `inbox -f` and `events
//!   --follow` stream: one JSON object per line. Bytes that would go to
//!   stdout (`get`, `recv`, `live watch`, `answer` without -o) go to a temp
//!   file named in `result.out`.
//! - Default is human output; errors print once (`idfon: …`, then `hint: …`)
//!   on stderr.
//! - `put` prints a bare ticket; `get`/`live watch` stream bytes.
//! - `--stdin-json` (hidden) replaces the request params wholesale from
//!   stdin, for RPC pass-through scripting.

use std::{
    env, io,
    path::{Path, PathBuf},
    process::{Command as StdCommand, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};

/// `print!`/`println!` for this crate: std's panic when the reader of stdout
/// is gone (`idfon inbox | head -1`), these end the program quietly.
macro_rules! print {
    ($($arg:tt)*) => { $crate::print_out(format_args!($($arg)*)) };
}
macro_rules! println {
    ($($arg:tt)*) => { $crate::print_out(format_args!("{}\n", format_args!($($arg)*))) };
}

mod card;
mod mcp_files;
mod mcp_server;
mod ux;
use idfon_client::{Client, ClientError};
use idfon_protocol::{
    encode_json,
    rpc::{self, Method},
    vcf::vcard_add_links,
    ApiError, DeliveryMode, DeliveryPolicy, ErrorCode, Request, Response, ResponseBody,
};
use serde_json::{json, Value};

/// The agent guide for this version (`idfon skill`, and the MCP server's
/// instructions).
pub const SKILL: &str = include_str!("../../../skills/idfon/SKILL.md");

/// The active profile (`--profile` / `IDFON_PROFILE`), set once in `run`.
// carried-state: scope=launch, ends=process exit; run sets it once from this invocation's flags (the MCP server runs each tool as a new process)
static PROFILE: OnceLock<Option<String>> = OnceLock::new();
/// `--json`, and the command as a dotted path (`card.send`): the `operation`
/// of the envelopes the CLI composes. Set once in `main`.
// carried-state: scope=launch, ends=process exit; main sets both once from this invocation's argv
static JSON: OnceLock<bool> = OnceLock::new();
static COMMAND: OnceLock<String> = OnceLock::new();
const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);
/// Auto-started daemons exit after this long with no connected clients.
const DAEMON_IDLE_EXIT_SECS: &str = "600";
/// `idfon --keep-alive`: spawned daemon never idles out.
// carried-state: scope=launch, ends=process exit; run sets it once from this invocation's flags
static KEEP_ALIVE: OnceLock<bool> = OnceLock::new();
/// Relay flags forwarded to an auto-started daemon (per-run parameter,
/// docs/relay-config.md).
// carried-state: scope=launch, ends=process exit; run sets it once from this invocation's flags
static RELAY_ARGS: OnceLock<Vec<String>> = OnceLock::new();

/// Locates idfond: next to the idfon binary first (cargo builds them
/// together), then PATH.
fn find_daemon_binary() -> Option<PathBuf> {
    let sibling = env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(|dir| dir.join("idfond")));
    match sibling {
        Some(path) if path.is_file() => Some(path),
        _ => env::var_os("PATH").and_then(|paths| {
            env::split_paths(&paths)
                .map(|dir| dir.join("idfond"))
                .find(|path| path.is_file())
        }),
    }
}

#[derive(Parser)]
#[command(
    name = "idfon",
    version,
    about = "idfon: message, share files and stream audio with your contacts, peer to peer",
    after_help = "Examples:
  idfon peer add carol.vcf               add a contact from a card, link or ticket
  idfon send bob \"hi\" --wait             message bob and print his reply
  idfon inbox --from bob                 messages you received
  idfon send bob --file notes.txt        send a file;  idfon recv -o copy.txt  to receive one
  idfon put notes.txt                    store a file, print a download ticket
  idfon get TICKET -o copy.txt           download a ticket
  idfon live publish song.wav --loop     broadcast audio, print a live ticket
  idfon call bob --file song.wav         1:1 call;  idfon answer  to take one
  idfon access ticket bob --expires 30d  let bob message you
  idfon access list                      who may do what;  idfon access revoke  takes it back
  idfon rpc peer.list                    any daemon method, raw JSON

Peers are named by name, alias or id everywhere. Add --json for machine output."
)]
struct Cli {
    /// Profile: a separate daemon, socket and data dir (default: IDFON_PROFILE)
    #[arg(long, global = true, value_name = "NAME")]
    profile: Option<String>,
    /// Daemon socket path (overrides the profile's)
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<String>,
    /// Daemon identity to act as
    #[arg(long, global = true, value_name = "ID")]
    identity: Option<String>,
    /// Machine output: one JSON envelope on stdout, errors included ({ok, result}
    /// or {ok: false, error}); `inbox -f` and `events --follow` print one JSON
    /// object per line
    #[arg(long, global = true)]
    json: bool,
    /// Auto-started daemon: disable idle shutdown (stays running until `idfon shutdown`)
    #[arg(long, global = true, hide = true)]
    keep_alive: bool,
    /// Auto-started daemon: relay URLs (per-run parameter; docs/relay-config.md)
    #[arg(long, global = true, value_name = "URLS", hide = true)]
    relay_urls: Option<String>,
    /// Auto-started daemon: drop IP transports (relay-only)
    #[arg(long, global = true, hide = true)]
    relay_only: bool,
    /// Auto-started daemon: file-transfer paths (auto, direct-only, any)
    #[arg(long, global = true, value_name = "POLICY", hide = true)]
    relay_bulk: Option<String>,
    /// Auto-started daemon: call-media paths (any, direct-only)
    #[arg(long, global = true, value_name = "POLICY", hide = true)]
    relay_media: Option<String>,
    /// Replace request params with a JSON document read from stdin
    #[arg(long, global = true, hide = true)]
    stdin_json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Send a message (`send bob "hi"`) or a file (`send bob --file F`) to a peer
    Send(SendArgs),
    /// Show messages you received (`--from PEER`, `--follow`)
    Inbox(InboxArgs),
    /// Save a file a peer sent you (waits for one if none arrived recently)
    Recv(RecvArgs),
    /// Manage contacts (`peer add` takes a .vcf card, an idfon://add or https://idfon.net/c/ link, or a ticket)
    #[command(subcommand)]
    Peer(PeerCmd),
    /// Rooms: group messaging with a member list
    #[command(subcommand)]
    Room(RoomCmd),
    /// Store a file; prints a download ticket anyone can use
    Put(PutArgs),
    /// Download a ticket (blob tickets: bytes; live tickets: record audio)
    Get(GetArgs),
    /// Live audio broadcasts: publish, list, stop, watch
    #[command(subcommand)]
    Live(LiveCmd),
    /// Call a peer 1:1, streaming FILE (blocks until they hang up)
    Call(CallArgs),
    /// Answer the next incoming 1:1 call and record it
    Answer(AnswerArgs),
    /// Who may do what: list it, grant or revoke it, hand out tickets
    #[command(subcommand)]
    Access(AccessCmd),
    /// Contact requests: messages from people who added you but aren't your contacts
    #[command(subcommand)]
    Request(RequestCmd),
    /// Show daemon status
    Status,
    /// Verify local identity and peer channel endpoint consistency
    Doctor,
    /// Stop the background daemon
    Shutdown,
    /// You: your name (there is one identity; contacts get tags instead)
    #[command(subcommand)]
    Identity(IdentityCmd),
    /// Tags on contacts (Work, Family…) and what each tag lets contacts see
    #[command(subcommand)]
    Tag(TagCmd),
    /// What contacts see of you by default: presence ("Online") and your photo
    Visibility(VisibilityArgs),
    /// Cards: a question with buttons (and fields) in someone's chat; read the answer
    #[command(subcommand)]
    Card(CardCmd),
    /// Ask someone (usually you, on your phone) to approve an action; exits 0
    /// only if they tap Allow. No answer in time counts as no.
    Ask(AskArgs),
    /// Your card: its short public link, vCard export, .vcf import
    #[command(subcommand)]
    Contact(ContactCmd),
    /// Fetch daemon events (follow with --follow)
    Events(EventsArgs),
    /// Block until a matching event arrives (`wait --type contact.request`); exits
    /// non-zero if none arrives within --timeout
    Wait(WaitArgs),
    /// Track async operations
    #[command(subcommand)]
    Operation(OperationCmd),
    /// MCP transport relay (user side): open a local socket to a peer's MCP server
    #[command(subcommand)]
    Mcp(McpCmd),
    /// Publish FILE to the edge's durable files store; prints its URL
    /// (the free tier is `idfon put`, a connected-only BlobTicket)
    Publish(PublishArgs),
    /// Loopback HTTP gateway for `idfon://` resources
    #[command(subcommand)]
    Gateway(GatewayCmd),
    /// Serve this identity's stored resources over HTTP/3 to granted peers
    #[command(subcommand)]
    Provider(ProviderCmd),
    /// Fetch an `idfon://<account>/<path>` resource through the gateway
    Fetch(FetchArgs),
    /// Print the public edge URL for a resource (`<ref>/<path>`)
    #[command(subcommand)]
    Web(WebCmd),
    /// Where idfon keeps things, and its settings (`config show`)
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Print the agent guide (SKILL.md) for this version of idfon
    Skill,
    /// Call any daemon method with raw JSON params (`rpc peer.list`)
    Rpc {
        /// Method name, e.g. peer.list (see docs/protocol.md)
        method: String,
        /// JSON params; `-` reads stdin; default `{}`
        params: Option<String>,
    },
}

#[derive(Subcommand)]
enum ProviderCmd {
    /// Serve a user-visible directory at `GET /fs/<path>` to granted peers
    Start {
        /// Absolute path of the directory to serve (live, in place)
        #[arg(long, value_name = "DIR")]
        root: String,
    },
    /// Stop this identity's H3 resource provider
    Stop,
}

#[derive(Subcommand)]
enum GatewayCmd {
    /// Bind this identity's loopback gateway; prints its URL and token
    Start,
    /// Stop this identity's loopback gateway
    Stop,
}

#[derive(clap::Args)]
struct FetchArgs {
    /// `idfon://<account>/<path>` resource URL
    url: String,
    /// Write the body to FILE instead of stdout
    #[arg(long, short = 'o')]
    out: Option<String>,
    /// Routing: `auto` (direct, then edge), `direct`, or `edge`. `edge` needs
    /// `IDFON_EDGE_URL` (and token/ticket) on the daemon.
    #[arg(long, default_value = "auto", value_parser = ["auto", "direct", "edge"])]
    prefer: String,
}

#[derive(Subcommand)]
enum WebCmd {
    /// Print the public edge URL for `<ref>/<path>` (needs IDFON_EDGE_URL on the daemon)
    Open {
        /// `<ref>/<path>` (path optional)
        target: String,
    },
}

#[derive(Subcommand)]
enum IdentityCmd {
    /// Show your identities: the card with your name, and the anonymous one
    List,
    /// Change your name (what your card shows)
    Rename {
        /// Your new name
        name: String,
    },
}

#[derive(Subcommand)]
enum TagCmd {
    /// List tags: contacts carrying each, and what it hides
    List,
    /// Put a tag on a contact: `idfon tag add bob Work`
    Add {
        /// Their name, alias or id
        peer: String,
        /// The tag; a new one is made
        tag: String,
    },
    /// Take a tag off a contact
    Remove {
        /// Their name, alias or id
        peer: String,
        /// The tag
        tag: String,
    },
    /// Create a tag or change what its contacts can't see
    Set {
        /// The tag
        name: String,
        /// Hide when you're online from contacts with this tag
        #[arg(long, conflicts_with = "show_presence")]
        hide_presence: bool,
        /// Let them see when you're online again
        #[arg(long)]
        show_presence: bool,
        /// Hide your photo from contacts with this tag
        #[arg(long, conflicts_with = "show_photo")]
        hide_photo: bool,
        /// Let them see your photo again
        #[arg(long)]
        show_photo: bool,
    },
    /// Rename a tag everywhere
    Rename {
        /// The tag as it is called now
        name: String,
        /// Its new name
        to: String,
    },
    /// Delete a tag (from every contact)
    Delete {
        /// The tag
        name: String,
    },
}

#[derive(Subcommand)]
enum CardCmd {
    /// Send a card: `idfon card send bob "Lunch?" --action yes=Yes --action no=No --wait`
    Send(CardSendArgs),
    /// Wait for an answer to a card you sent (`--card compose` for + actions).
    /// With --card, an answer that came before and wasn't printed yet counts
    Wait {
        /// Only answers from this peer
        #[arg(value_name = "PEER")]
        peer: Option<String>,
        /// Only answers to this card id
        #[arg(long)]
        card: Option<String>,
        /// How long to wait (default 5m)
        #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "5m")]
        timeout: Duration,
    },
}

#[derive(clap::Args)]
struct CardSendArgs {
    /// Who to send to: a peer name, alias or id
    #[arg(value_name = "PEER")]
    peer: String,
    /// The card's title
    #[arg(value_name = "TITLE")]
    title: String,
    /// A line under the title
    #[arg(long)]
    subtitle: Option<String>,
    /// A button: ID=TITLE (repeat for more)
    #[arg(long = "action", value_name = "ID=TITLE")]
    actions: Vec<String>,
    /// Show this action's button as destructive (red)
    #[arg(long = "danger", value_name = "ID")]
    danger: Vec<String>,
    /// A text field: ID=LABEL (repeat); what's typed comes back with the action
    #[arg(long = "field", value_name = "ID=LABEL")]
    fields: Vec<String>,
    /// SF Symbol for the card, e.g. fork.knife
    #[arg(long)]
    glyph: Option<String>,
    /// An https page the card opens
    #[arg(long)]
    url: Option<String>,
    /// During a call with them, open it over their screen (the call companion)
    #[arg(long)]
    sheet: bool,
    /// The card's id; send the same id again to change it in place
    #[arg(long)]
    id: Option<String>,
    /// What kind of card (default: card)
    #[arg(long, default_value = "card")]
    kind: String,
    /// Wait for their answer and print it
    #[arg(long)]
    wait: bool,
    /// How long --wait waits (default 5m)
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "5m")]
    timeout: Duration,
}

#[derive(clap::Args)]
struct AskArgs {
    /// The question: what you want to do, e.g. "Delete the build folder?"
    #[arg(value_name = "QUESTION")]
    question: String,
    /// Who decides: a contact, usually the idfon app on your phone
    /// (default: the ask.peer setting)
    #[arg(long, value_name = "PEER")]
    to: Option<String>,
    /// More detail under the question: what exactly will happen
    #[arg(long)]
    detail: Option<String>,
    /// The approve button's label
    #[arg(long, default_value = "Allow")]
    allow: String,
    /// The deny button's label
    #[arg(long, default_value = "Deny")]
    deny: String,
    /// How long to wait; no answer counts as no (default 5m)
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "5m")]
    timeout: Duration,
}

#[derive(clap::Args)]
struct VisibilityArgs {
    /// Show when you're online: on | off (off until you turn it on; omit to just print)
    #[arg(long, value_parser = ["on", "off"])]
    presence: Option<String>,
    /// Show your photo: on | off (on until you turn it off)
    #[arg(long, value_parser = ["on", "off"])]
    photo: Option<String>,
}

#[derive(Subcommand)]
enum PeerCmd {
    /// List peers
    List,
    /// Add a contact: a .vcf card, an idfon://add/ link, a short link (https://idfon.net/c/…), a
    /// contact card or MCP ticket (JSON), or REF with --endpoint-id and --device-set
    Add {
        /// carol.vcf | idfon://add/... | https://idfon.net/c/... | card JSON (`status`'s
        /// `contact_ticket`) | MCP ticket JSON | a peer id with --endpoint-id/--endpoint-addr
        #[arg(value_name = "INPUT")]
        peer_ref: Option<String>,
        /// Stable account/virtual ID; defaults to REF for legacy direct peers
        #[arg(long = "account-id")]
        account_id: Option<String>,
        /// What to call them (default: the name on their card)
        #[arg(long)]
        name: Option<String>,
        /// A device's endpoint id
        #[arg(long = "endpoint-id")]
        endpoint_id: Option<String>,
        /// Where that device can be reached (JSON), as `peer resolve` shows it
        #[arg(long = "endpoint-addr")]
        endpoint_addr: Option<String>,
        /// Legacy call handling, mapped to a ring score: auto | bar (50) |
        /// call_kit (80). auto = the shell's default for the contact's kind
        #[arg(long = "call-mode", value_name = "MODE")]
        call_mode: Option<String>,
        /// Add from an MCP contact ticket (JSON): fills ref/endpoint fields
        /// and caches the ticket's server/discover offline
        #[arg(long = "mcp-ticket", value_name = "JSON")]
        mcp_ticket: Option<String>,
        /// The contact's signed device set (a `d1.` token, their `status`'s
        /// `identity.device_set`): needed when --endpoint-id is not the id
        #[arg(long = "device-set", value_name = "TOKEN")]
        device_set: Option<String>,
    },
    /// Update a peer
    Update {
        /// Their name, alias or id
        #[arg(value_name = "REF")]
        peer_ref: String,
        /// What to call them from now on
        #[arg(long)]
        name: Option<String>,
        /// Their main device's endpoint id
        #[arg(long = "endpoint-id")]
        endpoint_id: Option<String>,
        /// Where that device can be reached (JSON), as `peer resolve` shows it
        #[arg(long = "endpoint-addr")]
        endpoint_addr: Option<String>,
        /// Legacy call handling, mapped to a ring score: auto | bar (50) |
        /// call_kit (80). auto = the shell's default for the contact's kind
        #[arg(long = "call-mode", value_name = "MODE")]
        call_mode: Option<String>,
        /// Replace the peer's aliases (repeatable); omit to keep them
        #[arg(long = "alias", value_name = "ALIAS")]
        aliases: Vec<String>,
        /// A newer signed device set for the contact (a `d1.` token)
        #[arg(long = "device-set", value_name = "TOKEN")]
        device_set: Option<String>,
    },
    /// Manage one peer's concrete devices
    Device {
        #[command(subcommand)]
        command: PeerDeviceCmd,
    },
    /// Remove a peer
    Remove {
        /// Their name, alias or id
        #[arg(value_name = "REF")]
        peer_ref: String,
    },
    /// Take nothing more from someone, in groups too: `peer block sam`. They
    /// can't tell. They stay in your groups for everyone else
    Block {
        /// A contact's name or id, or the id of someone who is no contact
        #[arg(value_name = "PEER")]
        peer_ref: String,
        /// What `peer blocked` calls them (default: the contact's name)
        #[arg(long)]
        name: Option<String>,
    },
    /// Take messages from someone you blocked again
    Unblock {
        /// Their name or id, as `idfon peer blocked` shows it
        #[arg(value_name = "PEER")]
        peer_ref: String,
    },
    /// List who is blocked
    Blocked,
    /// Resolve a peer reference to live connection info
    Resolve {
        /// Their name, alias or id
        #[arg(value_name = "REF")]
        peer_ref: String,
    },
    /// Show peer details
    Show {
        /// Their name, alias or id
        #[arg(value_name = "REF")]
        peer_ref: String,
    },
    /// Show peer connectivity status
    Status {
        /// Their name, alias or id
        #[arg(value_name = "REF")]
        peer_ref: String,
    },
}

#[derive(Subcommand)]
enum ContactCmd {
    /// Print a new invite to your card for one person (https://idfon.net/c/…)
    ///
    /// Send it to one person. It works once, for 7 days: whoever adds you from it is added to
    /// your contacts when their first message arrives. Each run makes a new one. The daemon
    /// needs an edge (`edge.url`).
    Invite,
    /// Export a vCard 3.0 card carrying the idfon contact ticket
    Export {
        /// Export the saved peer REF's card instead of this identity's own
        #[arg(long)]
        peer: Option<String>,
        /// Keep this device's IP addresses in its own card (for someone in
        /// front of you, or LAN tests); otherwise cards may carry the relay
        /// URL only
        #[arg(long)]
        direct: bool,
        /// Write to FILE instead of stdout
        #[arg(long, short = 'o')]
        out: Option<String>,
    },
    /// Add every idfon card in a vCard file as a peer (FILE may be '-' for stdin)
    Import {
        /// The .vcf file
        #[arg(value_name = "FILE")]
        file: Option<String>,
    },
}

#[derive(Subcommand)]
enum PeerDeviceCmd {
    /// Add a device endpoint to an existing account peer
    Add {
        /// Their name, alias or id
        #[arg(value_name = "PEER")]
        peer_ref: String,
        /// The device's endpoint id
        #[arg(long = "endpoint-id")]
        endpoint_id: String,
        /// Where that device can be reached (JSON), as `peer resolve` shows it
        #[arg(long = "endpoint-addr")]
        endpoint_addr: Option<String>,
        /// What to call the device, e.g. "Laptop"
        #[arg(long)]
        label: Option<String>,
        /// What kind of device it is, e.g. mobile or desktop
        #[arg(long = "device-class")]
        device_class: Option<String>,
        /// What the device can do, e.g. message.receive (repeatable)
        #[arg(long = "capability")]
        capabilities: Vec<String>,
    },
    /// Update an existing device endpoint
    Update {
        /// Their name, alias or id
        #[arg(value_name = "PEER")]
        peer_ref: String,
        /// The device's endpoint id
        #[arg(long = "endpoint-id")]
        endpoint_id: String,
        /// Where that device can be reached (JSON), as `peer resolve` shows it
        #[arg(long = "endpoint-addr")]
        endpoint_addr: Option<String>,
        /// What to call the device, e.g. "Laptop"
        #[arg(long)]
        label: Option<String>,
        /// What kind of device it is, e.g. mobile or desktop
        #[arg(long = "device-class")]
        device_class: Option<String>,
        /// What the device can do, e.g. message.receive (repeatable)
        #[arg(long = "capability")]
        capabilities: Vec<String>,
    },
    /// Remove a device endpoint
    Remove {
        /// Their name, alias or id
        #[arg(value_name = "PEER")]
        peer_ref: String,
        /// The device's endpoint id
        #[arg(long = "endpoint-id")]
        endpoint_id: String,
    },
}

#[derive(clap::Args)]
struct SendArgs {
    /// Who to send to: a peer name, alias or id
    #[arg(value_name = "PEER")]
    peer: Option<String>,
    /// The message text (or use --text); with --file, sent right after the file
    #[arg(value_name = "MESSAGE", conflicts_with = "text")]
    message: Option<String>,
    /// The message text
    #[arg(long)]
    text: Option<String>,
    /// Send FILE (or stdin when FILE is omitted); waits for delivery
    #[arg(long, value_name = "FILE", num_args = 0..=1, default_missing_value = "-")]
    file: Option<String>,
    /// After sending text, wait for the peer's reply and print it (not with
    /// --file, which waits for delivery)
    #[arg(long, conflicts_with = "file")]
    wait: bool,
    /// How long --wait waits (default 60s)
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "60s", conflicts_with = "file")]
    timeout: Duration,
    /// Legacy: use `idfon live publish` / `idfon call`
    #[arg(long, hide = true)]
    stream: bool,
    #[arg(long, hide = true, conflicts_with_all = ["text", "loop_playback"])]
    video: bool,
    #[arg(long, hide = true, conflicts_with_all = ["peer", "text", "file", "stop", "name", "loop_playback"])]
    list: bool,
    #[arg(long, hide = true, conflicts_with_all = ["peer", "text", "file", "list", "name", "loop_playback"])]
    stop: Option<String>,
    #[arg(long, hide = true)]
    seconds: Option<u64>,
    #[arg(long = "loop", hide = true)]
    loop_playback: bool,
    #[arg(long = "no-relay", hide = true)]
    no_relay: bool,
    #[arg(long, hide = true)]
    name: Option<String>,
    /// Thread into a room (prefer `idfon room send`)
    #[arg(long, hide = true)]
    conversation: Option<String>,
    /// Send once per KEY: running it again with the same KEY sends nothing new
    /// (default: every run sends)
    #[arg(long = "idempotency-key", value_name = "KEY")]
    idempotency_key: Option<String>,
    /// Holder-issued capability ticket token (see `idfon access ticket`).
    #[arg(long = "capability-ticket")]
    capability_ticket: Option<String>,
    /// Try each of their devices this many more times before giving up (default 4, 5 at most)
    #[arg(long)]
    retries: Option<u64>,
    /// Delivery policy: failover (default), one, or all
    #[arg(long, value_parser = ["failover", "one", "all"], default_value = "failover")]
    delivery: String,
    /// Restrict delivery to these endpoint IDs (repeatable)
    #[arg(long = "endpoint-id")]
    endpoint_ids: Vec<String>,
    /// Restrict delivery to a device class, e.g. mobile or desktop
    #[arg(long = "device-class")]
    device_class: Option<String>,
    /// Optional per-turn caller context (unsigned, untrusted data): the active
    /// caller-side state the frontend applied, e.g. the speech pipeline.
    /// Peer text only.
    #[arg(long, hide = true, conflicts_with_all = ["file", "stream"])]
    context: Option<String>,
}

#[derive(clap::Args)]
struct RecvArgs {
    /// Only files from this peer (name, alias or id)
    #[arg(long)]
    from: Option<String>,
    /// Save to FILE (default: stdout)
    #[arg(long, short = 'o')]
    out: Option<String>,
    /// Take a file that already arrived within this window: the oldest one you
    /// haven't saved yet (default 2m)
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "2m")]
    since: Duration,
    /// Give up waiting after this long
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "60s")]
    timeout: Duration,
    /// Legacy: use `idfon answer`
    #[arg(long, hide = true)]
    stream: bool,
    #[arg(long, hide = true, value_parser = ux::parse_recording_secs)]
    seconds: Option<u64>,
    #[arg(long, hide = true, value_parser = ux::parse_recording_secs)]
    wait: Option<u64>,
    #[arg(long, hide = true)]
    video: bool,
    #[arg(long, hide = true)]
    quality: Option<String>,
    #[arg(long = "no-relay", hide = true)]
    no_relay: bool,
}

#[derive(clap::Args)]
struct InboxArgs {
    /// Only messages from this peer
    #[arg(long)]
    from: Option<String>,
    /// Keep printing new messages as they arrive (with --json: one JSON event
    /// per line instead of one envelope)
    #[arg(long, short = 'f')]
    follow: bool,
    /// Only messages since your last `inbox --new` (the first shows all; kept per
    /// contact with --from)
    #[arg(long)]
    new: bool,
    /// Show at most N recent messages
    #[arg(long, short = 'n', default_value_t = 20)]
    limit: usize,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the home, config file, data dir and socket for this profile
    Path,
    /// Print every setting: its value, where it came from, its env var
    Show,
    /// Save a setting to the config file: `config set edge.url https://…`
    Set {
        /// Key (`edge.url`) or env var name (`IDFON_EDGE_URL`)
        key: String,
        /// Its new value
        value: String,
    },
    /// Remove a setting from the config file
    Unset {
        /// Key (`edge.url`) or env var name (`IDFON_EDGE_URL`)
        key: String,
    },
}

#[derive(Subcommand)]
enum LiveCmd {
    /// Broadcast an audio FILE (.wav); prints the live ticket and returns (the
    /// daemon keeps broadcasting until `live stop ID`)
    Publish {
        /// The .wav file, or a video file with --video
        file: String,
        /// Repeat the file forever
        #[arg(long = "loop")]
        loop_playback: bool,
        /// Publish video (adaptive renditions) instead of audio
        #[arg(long)]
        video: bool,
        /// Stable broadcast name
        #[arg(long)]
        name: Option<String>,
        /// Forbid relayed connections
        #[arg(long = "no-relay")]
        no_relay: bool,
    },
    /// List running broadcasts
    List,
    /// Stop a broadcast by id (see `live list`)
    Stop {
        /// The broadcast's id
        id: String,
    },
    /// Record a live ticket to FILE (default: stdout)
    Watch {
        /// The live ticket (`live publish` prints one)
        ticket: String,
        /// Save to FILE (default: stdout)
        #[arg(long, short = 'o')]
        out: Option<String>,
        /// Stop after this long, 10m at most
        #[arg(long, value_name = "DURATION", value_parser = ux::parse_recording, default_value = "15s")]
        duration: Duration,
        /// Record the video instead of the audio
        #[arg(long)]
        video: bool,
        /// Video rendition: low, mid, high, highest
        #[arg(long)]
        quality: Option<String>,
        /// Direct connections only: fail rather than go through a relay
        #[arg(long = "no-relay")]
        no_relay: bool,
    },
}

#[derive(clap::Args)]
struct CallArgs {
    /// Who to call
    peer: String,
    /// Audio file to stream (.wav; default: stdin)
    #[arg(long)]
    file: Option<String>,
    /// Hang up after this long
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration)]
    duration: Option<Duration>,
    /// Direct connections only: fail rather than go through a relay
    #[arg(long = "no-relay")]
    no_relay: bool,
}

#[derive(clap::Args)]
struct AnswerArgs {
    /// Only answer this peer (name, alias, id or endpoint id; a call from any
    /// of its devices), or a caller's endpoint id
    #[arg(long)]
    from: Option<String>,
    /// Record the call to FILE (default: stdout)
    #[arg(long, short = 'o')]
    out: Option<String>,
    /// Give up if nobody calls within this long, 10m at most
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_recording, default_value = "2m")]
    timeout: Duration,
    /// Hang up and stop recording after this long, 10m at most
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_recording, default_value = "60s")]
    duration: Duration,
    /// Record the video instead of the audio
    #[arg(long)]
    video: bool,
    /// Video rendition: low, mid, high, highest
    #[arg(long)]
    quality: Option<String>,
    /// Direct connections only: fail rather than go through a relay
    #[arg(long = "no-relay")]
    no_relay: bool,
}

#[derive(clap::Args)]
struct EventsArgs {
    /// Keep printing events as they happen, one per line
    #[arg(long)]
    follow: bool,
    /// Only events after this cursor, as an earlier run printed it
    #[arg(long)]
    after: Option<String>,
    /// Only this type, e.g. message.received
    #[arg(long = "type")]
    event_type: Option<String>,
}

#[derive(Subcommand)]
enum RoomCmd {
    /// Create a room: `room create team --member bob`
    Create {
        /// Room name
        #[arg(value_name = "NAME")]
        room_name: Option<String>,
        #[arg(long, hide = true)]
        id: Option<String>,
        #[arg(long, hide = true)]
        name: Option<String>,
        /// Peer ref (id, name, or alias) to add as a member; repeatable
        #[arg(long = "member")]
        members: Vec<String>,
        /// The ticket an agent among the members gave you, without which it
        /// refuses the group; repeatable
        #[arg(long = "capability-ticket", value_name = "PEER=TOKEN")]
        capability_tickets: Vec<String>,
        /// Keep the group's calls open when their last member leaves (its
        /// `close=never` policy, which the members share)
        #[arg(long = "keep-call-open")]
        keep_call_open: bool,
    },
    /// List rooms
    List,
    /// Send a message to every member: `room send team "hi"`
    Send {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
        /// The message text (or use --text)
        #[arg(value_name = "MESSAGE", conflicts_with = "text", required_unless_present = "text")]
        message: Option<String>,
        /// The message text
        #[arg(long)]
        text: Option<String>,
        /// Send once per KEY: running it again with the same KEY sends nothing new
        #[arg(long = "idempotency-key")]
        idempotency_key: Option<String>,
        /// Holder-issued capability ticket token (see `idfon access ticket`).
        #[arg(long = "capability-ticket")]
        capability_ticket: Option<String>,
        /// Try each member's devices this many more times before giving up (default 4, 5 at most)
        #[arg(long)]
        retries: Option<u64>,
        /// Delivery policy applied independently to each room member
        #[arg(long, value_parser = ["failover", "one", "all"], default_value = "failover")]
        delivery: String,
        /// Restrict delivery to these endpoint ids (repeatable)
        #[arg(long = "endpoint-id")]
        endpoint_ids: Vec<String>,
        /// Restrict delivery to a device class, e.g. mobile or desktop
        #[arg(long = "device-class")]
        device_class: Option<String>,
    },
    /// Add people to a group: `room add team sam kim`. Every member sees who
    /// added them; someone taken out before is back in
    Add {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
        /// Your contacts, by name or id
        #[arg(value_name = "PEER", required = true)]
        members: Vec<String>,
        /// The ticket an agent among them gave you, without which it refuses
        /// the group; repeatable
        #[arg(long = "capability-ticket", value_name = "PEER=TOKEN")]
        capability_tickets: Vec<String>,
    },
    /// Take someone out of a group, for everyone: `room remove team sam`.
    /// They can't read or write in it any more, and every member sees it
    Remove {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
        /// The member's name or id
        #[arg(value_name = "PEER")]
        member: String,
    },
    /// Leave a room. A group's other members are told; one of them can add you
    /// again
    Leave {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
    },
    /// The room's group call (signaling only: media is the app's)
    Call {
        #[command(subcommand)]
        command: RoomCallCmd,
    },
}

#[derive(Subcommand)]
enum RoomCallCmd {
    /// Join the room's call, starting one if none runs (12 people at most)
    Join {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
        /// This member's published broadcast ticket
        #[arg(long)]
        ticket: String,
        /// This member's dial address JSON
        #[arg(long)]
        addr: Option<String>,
        /// The codec of the audio in that broadcast, e.g. opus
        #[arg(long = "audio-codec")]
        audio_codec: Option<String>,
    },
    /// Leave the room's call
    Leave {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
    },
    /// Show the room's call: session, roster, and whether this member is in it
    Status {
        /// Room name or id
        #[arg(value_name = "ROOM")]
        room: String,
    },
}

#[derive(clap::Args)]
struct WaitArgs {
    /// Event type, e.g. message.received or contact.request (default: any)
    #[arg(long = "type")]
    event_type: Option<String>,
    /// Only events after this cursor (default: only events newer than now)
    #[arg(long)]
    after: Option<String>,
    /// Give up after this long
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "30s")]
    timeout: Duration,
}

#[derive(Subcommand)]
enum OperationCmd {
    /// Fetch operation state
    Get {
        /// The operation's id, as `send --json` prints it
        operation_id: String,
    },
    /// Wait until an operation is delivered; exits non-zero if it failed, expired
    /// or was cancelled, or is still pending after --timeout
    Wait {
        /// The operation's id, as `send --json` prints it
        operation_id: String,
        /// Give up after this long
        #[arg(long, value_name = "DURATION", value_parser = ux::parse_duration, default_value = "60s")]
        timeout: Duration,
    },
    /// Cancel an operation
    Cancel {
        /// The operation's id, as `send --json` prints it
        operation_id: String,
    },
}

#[derive(Subcommand)]
enum AccessCmd {
    /// Show who may do what: everyone, or `access list bob`
    ///
    /// message.receive: they may message you. message.send: you may message them. "in GROUP":
    /// there only. "taken back": revoked, so a ticket or a group doesn't give it either. A ticket
    /// you gave out that nobody has used yet is not listed: idfon keeps no record of those.
    List {
        /// Peer name, alias, id or endpoint id, or a 64-hex key
        peer: Option<String>,
    },
    /// Check a capability for a peer: `access check bob message.send`
    Check {
        /// Peer name, alias, id or endpoint id, or a 64-hex key
        peer: Option<String>,
        /// Capability (default message.send: may you message them?)
        capability: Option<String>,
        #[arg(long, hide = true)]
        subject: Option<String>,
        #[arg(long = "capability", hide = true)]
        capability_flag: Option<String>,
    },
    /// Grant yourself a capability for a peer (default: send to and receive from them)
    #[command(alias = "allow")]
    Grant {
        /// Peer name, alias, id or endpoint id (keyed on its peer id), or a
        /// 64-hex key not yet added; a name two peers share is refused
        peer: Option<String>,
        /// Capabilities (default: message.send message.receive)
        capabilities: Vec<String>,
        /// Accept a capability name idfon doesn't know: another program's own
        #[arg(long)]
        custom: bool,
        #[arg(long, hide = true)]
        subject: Option<String>,
        #[arg(long = "capability", hide = true)]
        capability_flag: Option<String>,
    },
    /// Take a capability back: `access revoke bob message.receive`
    ///
    /// It ends in groups you share too, and tickets you gave them for it stop working. `access
    /// grant` gives it again. It holds on this device; your other devices keep what they have.
    Revoke {
        /// Peer name, alias, id or endpoint id, or a 64-hex key
        peer: String,
        /// Capabilities, as `idfon access list` shows them
        #[arg(required = true, value_name = "CAPABILITY")]
        capabilities: Vec<String>,
    },
    /// Make a ticket that lets PEER message you: `access ticket bob --expires 30d`
    Ticket(TicketArgs),
}

#[derive(Subcommand)]
enum RequestCmd {
    /// List pending contact requests, newest first
    List,
    /// Add the sender as a contact and deliver their messages: `request accept REQ --name sam`
    Accept {
        /// Request id (from `idfon request list`)
        #[arg(value_name = "REQ")]
        request_id: String,
        /// Name for the new contact (default: a short id)
        #[arg(long)]
        name: Option<String>,
        /// Admit them to this room only (name or id), e.g. a group join
        #[arg(long, value_name = "ROOM")]
        conversation: Option<String>,
    },
    /// Drop a contact request (`--block` also refuses their future messages)
    Decline {
        /// Request id (from `idfon request list`)
        #[arg(value_name = "REQ")]
        request_id: String,
        /// Also refuse the sender's future messages
        #[arg(long)]
        block: bool,
    },
    /// Let a blocked sender make contact requests again
    Unblock {
        /// The sender's id (`peer_id` in `request list --json`)
        #[arg(value_name = "PEER_ID")]
        peer_id: String,
    },
}

#[derive(Subcommand)]
enum McpCmd {
    /// Open a per-peer local socket, spliced to the peer's idfon/mcp/1 stream
    /// (connect with `idfon-mcp connect --uds <socket>`); requires an
    /// `mcp.transport` grant for the peer
    Listen {
        /// The peer whose MCP server to use: their name, alias or id
        #[arg(long, value_name = "PEER")]
        to: String,
    },
    /// Run idfon as an MCP server over stdio: commands are tools (`peer list`
    /// is `peer_list`), except those that change who may reach you or
    /// idfon's settings; add to a client as `idfon mcp server`
    Server,
    /// Set the local MCP server that inbound idfon/mcp/1 streams are spliced
    /// to (persisted; `IDFON_MCP_COMMAND` still overrides per process). Pass
    /// an empty command to disable the relay.
    Configure {
        /// The command that runs your MCP server over stdio
        #[arg(long, value_name = "CMD", default_value = "")]
        command: String,
    },
}

#[derive(clap::Args)]
struct TicketArgs {
    /// Who the ticket is for: peer name, alias, id or endpoint id, or a 64-hex key
    peer: Option<String>,
    #[arg(long, hide = true)]
    subject: Option<String>,
    /// Limit the ticket to one room
    #[arg(long)]
    conversation: Option<String>,
    /// What it allows (default message.receive: the holder may message you)
    #[arg(long, alias = "cap")]
    capability: Option<String>,
    /// Expiry: 2026-12-31, an RFC 3339 time, or a duration like 30d
    #[arg(long, alias = "expires-at", value_parser = ux::parse_expiry)]
    expires: Option<String>,
    /// Bound the ticket to a resource path prefix (e.g. /fs/public)
    #[arg(long = "path-scope")]
    path_scope: Option<String>,
}

#[derive(clap::Args)]
struct PutArgs {
    /// File to store (default: stdin)
    #[arg(value_name = "FILE", conflicts_with = "file")]
    path: Option<String>,
    #[arg(long, hide = true)]
    file: Option<String>,
    /// An id to keep it under (default: a new one)
    #[arg(long = "resource-id")]
    resource_id: Option<String>,
    /// Mime type to tag the resource with (inferred from the file extension
    /// when omitted, e.g. video/mp4 for .mp4)
    #[arg(long)]
    mime: Option<String>,
}

#[derive(clap::Args)]
struct PublishArgs {
    /// File to publish
    file: String,
    /// Stable mutable name, e.g. phonon-31m/bundle.json (content still gets a
    /// hashed URL; the name points at the same bytes)
    #[arg(long)]
    name: Option<String>,
    /// Edge base URL (default IDFON_EDGE_URL on the daemon)
    #[arg(long)]
    url: Option<String>,
    /// The environment variable that holds the upload token for --url (default: the daemon's
    /// IDFON_FILES_TOKEN, then IDFON_EDGE_TOKEN, which go to the configured edge only)
    #[arg(long, value_name = "NAME")]
    token_env: Option<String>,
    /// Rental term, e.g. 30d, 12h, 90m (the edge may cap it). User publishes
    /// default to 24h; without a paid tier a user pin cannot exceed that.
    #[arg(long, value_name = "DURATION", value_parser = ux::parse_seconds)]
    expires_in: Option<u64>,
    /// Operational file: never expires (requires the edge operations token,
    /// IDFON_FILES_OPS_TOKEN).
    #[arg(long, conflicts_with = "expires_in")]
    permanent: bool,
}

#[derive(clap::Args)]
struct GetArgs {
    /// The ticket: from `put` or a message, or a live one
    ticket: String,
    /// Save to FILE (default: stdout)
    #[arg(long, short = 'o')]
    out: Option<String>,
    /// Live tickets only: stop recording after this many seconds (default 15,
    /// 600 at most)
    #[arg(long, value_parser = ux::parse_recording_secs)]
    seconds: Option<u64>,
    /// Live tickets only: record encoded video (Annex B .h264) instead of audio
    #[arg(long)]
    video: bool,
    /// Video only: rendition quality (low, mid, high, highest)
    #[arg(long)]
    quality: Option<String>,
    /// Live tickets only: forbid relayed connections
    #[arg(long = "no-relay")]
    no_relay: bool,
}

fn print_out(text: std::fmt::Arguments) {
    if let Err(error) = io::Write::write_fmt(&mut io::stdout().lock(), text) {
        eprintln!("idfon: {}", stdout_error(error));
        std::process::exit(1);
    }
}

/// A failed write to stdout. A reader that went away (`| head -1`) has what
/// it wanted: that ends the program here, quietly and with success.
fn stdout_error(error: io::Error) -> io::Error {
    if error.kind() == io::ErrorKind::BrokenPipe {
        std::process::exit(0);
    }
    io::Error::new(error.kind(), format!("cannot write to stdout: {error}"))
}

fn main() {
    // Shared subscriber on stderr; stdout stays reserved for the CLI's output
    // contracts. Conservative default so borrowed iroh/daemon noise stays quiet.
    idfon_telemetry::init("idfon", "warn");
    let matches = Cli::command()
        .try_get_matches()
        .unwrap_or_else(|error| usage_error(error));
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|error| usage_error(error));
    let mut path = Vec::new();
    let mut level = &matches;
    while let Some((name, sub)) = level.subcommand() {
        path.push(name);
        level = sub;
    }
    COMMAND.set(path.join(".")).expect("main runs once");
    JSON.set(cli.json).expect("main runs once");
    if let Err(error) = run(cli) {
        report(&error);
        std::process::exit(1);
    }
}

fn json_output() -> bool {
    JSON.get().copied().unwrap_or(false)
}

fn command_name() -> String {
    COMMAND.get().cloned().unwrap_or_default()
}

/// A bad command line. Under `--json` it is a failure envelope like any other
/// error (exit 2, as clap's); help and version print as usual.
fn usage_error(error: clap::Error) -> ! {
    use clap::error::ErrorKind;
    let shows_text = matches!(
        error.kind(),
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    if shows_text || !env::args_os().any(|arg| arg == "--json") {
        error.exit();
    }
    // The first paragraph: clap's usage lines and --help pointer are for people.
    let text = error.render().to_string();
    let first = text.trim().split("\n\n").next().unwrap_or_default();
    let message = first.strip_prefix("error: ").unwrap_or(first).to_owned();
    let _ = print_envelope(&failure_envelope("cli", ErrorCode::InvalidRequest, message));
    std::process::exit(2);
}

/// The daemon's failure envelope as an error: `main` reports it once (see
/// [`report`]); its hint comes from [`hint_for`]. The value is what there is
/// to show all the same, such as the operation of a send that failed: `--json`
/// prints it as `result`, next to `error`.
#[derive(Debug)]
struct Failure(Response, Option<Value>);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0.body {
            ResponseBody::Failure { error, .. } => write!(f, "{:?}: {}", error.code, error.message),
            ResponseBody::Success { .. } => write!(f, "request failed"),
        }
    }
}

impl std::error::Error for Failure {}

/// A failure envelope in the daemon's shape, for an error the CLI raised.
fn failure_envelope(operation: &str, code: ErrorCode, message: String) -> Response {
    Response {
        version: idfon_protocol::PROTOCOL_VERSION,
        id: "cli".into(),
        ok: false,
        body: ResponseBody::Failure {
            operation: operation.to_owned(),
            error: ApiError {
                code,
                message,
                retryable: false,
                retry_after_ms: None,
                next: Vec::new(),
            },
        },
    }
}

/// A success envelope in the daemon's shape for a result the CLI composed:
/// `operation` is the command (`card.send`), `id` is `cli`.
fn cli_envelope(result: Value) -> Response {
    Response {
        version: idfon_protocol::PROTOCOL_VERSION,
        id: "cli".into(),
        ok: true,
        body: ResponseBody::Success {
            operation: command_name(),
            result,
        },
    }
}

/// `--json` output: one envelope on stdout.
fn print_envelope(response: &Response) -> io::Result<()> {
    println!("{}", serde_json::to_string(response).map_err(io::Error::other)?);
    Ok(())
}

/// Prints the result the CLI composed, as an envelope.
fn print_result(result: Value) -> io::Result<()> {
    print_envelope(&cli_envelope(result))
}

/// Reports a failed command once. `--json`: the failure envelope on stdout
/// (the daemon's, or one made from the CLI's error), its hint in
/// `error.next`. Otherwise `idfon: <error>`, then `hint: <hint>`, on stderr.
fn report(error: &io::Error) {
    let daemon = error.get_ref().and_then(|inner| inner.downcast_ref::<Failure>());
    let mut envelope = match daemon {
        Some(Failure(response, _)) => response.clone(),
        None => {
            let code = match error.kind() {
                io::ErrorKind::TimedOut => ErrorCode::Timeout,
                io::ErrorKind::PermissionDenied => ErrorCode::CapabilityDenied,
                _ => ErrorCode::InvalidRequest,
            };
            failure_envelope(&command_name(), code, error.to_string())
        }
    };
    let hint = match (&envelope.body, daemon) {
        (ResponseBody::Failure { operation, error }, Some(_)) => hint_for(operation, &error.code, &error.message),
        _ => None,
    };
    if json_output() {
        if let (ResponseBody::Failure { error, .. }, Some(hint)) = (&mut envelope.body, &hint) {
            if !error.next.contains(hint) {
                error.next.push(hint.clone());
            }
        }
        let mut envelope = serde_json::to_value(envelope).unwrap_or_default();
        if let Some(Failure(_, Some(result))) = daemon {
            envelope["result"] = result.clone();
        }
        println!("{envelope}");
    } else {
        eprintln!("idfon: {error}");
        if let Some(hint) = hint {
            eprintln!("hint: {hint}");
        }
    }
}

/// Whether `text` can be a peer's id: 32 bytes as hex, or as base32 (how
/// other iroh tools print one).
fn is_peer_id(text: &str) -> bool {
    match text.len() {
        64 => text.bytes().all(|b| b.is_ascii_hexdigit()),
        52 => text.bytes().all(|b| b.is_ascii_alphanumeric()),
        _ => false,
    }
}

/// An error that `--json` reports as `timeout` (a wait that ran out).
fn timed_out(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

/// `--out -` is stdout, as `-` is stdin for the commands that read: it wrote
/// a file named "-".
fn dash_is_stdout(command: &mut Command) {
    let out = match command {
        Command::Get(args) => &mut args.out,
        Command::Recv(args) => &mut args.out,
        Command::Fetch(args) => &mut args.out,
        Command::Answer(args) => &mut args.out,
        Command::Live(LiveCmd::Watch { out, .. }) | Command::Contact(ContactCmd::Export { out, .. }) => out,
        _ => return,
    };
    if out.as_deref() == Some("-") {
        *out = None;
    }
}

fn run(mut cli: Cli) -> io::Result<()> {
    dash_is_stdout(&mut cli.command);
    KEEP_ALIVE.set(cli.keep_alive).expect("run called once");
    let mut relay_args = Vec::new();
    if let Some(urls) = &cli.relay_urls {
        relay_args.extend(["--relay-urls".to_string(), urls.clone()]);
    }
    if cli.relay_only {
        relay_args.push("--relay-only".to_string());
    }
    if let Some(bulk) = &cli.relay_bulk {
        relay_args.extend(["--relay-bulk".to_string(), bulk.clone()]);
    }
    if let Some(media) = &cli.relay_media {
        relay_args.extend(["--relay-media".to_string(), media.clone()]);
    }
    RELAY_ARGS.set(relay_args).expect("run called once");
    let profile = idfon_config::paths::profile(cli.profile.as_deref());
    PROFILE.set(profile.clone()).expect("run called once");
    let default_socket = idfon_config::paths::socket(profile.as_deref()).display().to_string();
    let socket: &str = cli.socket.as_deref().unwrap_or(&default_socket);
    let identity = cli.identity.as_deref();
    let json = cli.json;

    match cli.command {
        Command::Shutdown => {
            // No auto-start here: shutting down a daemon we just spawned is a no-op.
            let mut client = Client::connect(socket)
                .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "daemon is not running"))?;
            let request = Request::call("cli-shutdown", &rpc::DaemonShutdown {});
            let response = client
                .request(&encode_json(&request).map_err(io::Error::other)?)
                .map_err(io::Error::other)?
                .json()
                .map_err(io::Error::other)?;
            if json || !response.ok {
                return finish(response, json);
            }
            println!("daemon stopped");
            Ok(())
        }
        Command::Contact(ContactCmd::Export { peer, direct, out }) => {
            cmd_contact_export(socket, identity, peer.as_deref(), direct, out.as_deref(), json)
        }
        Command::Contact(ContactCmd::Import { file }) => {
            cmd_contact_import(socket, identity, file.as_deref(), None, json)
        }
        Command::Contact(ContactCmd::Invite) => cmd_contact_invite(socket, identity, json),
        Command::Put(args) => cmd_put(
            socket,
            args.path.or(args.file).as_ref(),
            args.resource_id,
            args.mime.as_ref(),
            json,
            identity,
        ),
        Command::Publish(args) => {
            // The daemon may run with another cwd; hand it an absolute path.
            let path = std::fs::canonicalize(&args.file)
                .map_err(|error| io::Error::new(error.kind(), format!("cannot read {}: {error}", args.file)))?;
            // The name, not the token: `ps` shows arguments to every local user.
            let token = args
                .token_env
                .map(|name| {
                    std::env::var(&name)
                        .ok()
                        .filter(|token| !token.is_empty())
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::InvalidInput, format!("--token-env: {name} is not set"))
                        })
                })
                .transpose()?;
            let params = rpc::FilePublish {
                path: path.display().to_string(),
                name: args.name,
                url: args.url,
                token,
                expires_in: args.expires_in,
                permanent: args.permanent,
            };
            let response = call(socket, &params, identity, false)?;
            if json || !response.ok {
                return finish(response, json);
            }
            println!("{}", result_str(&response, "url"));
            Ok(())
        }
        Command::Get(args) => {
            // Tickets are self-describing: live tickets carry an "ilv1:" (or legacy "iroh-live:")
            // scheme prefix, blob tickets start with "blob".
            if args.ticket.starts_with("ilv1:") || args.ticket.starts_with("iroh-live:") {
                cmd_listen(
                    socket,
                    &args.ticket,
                    args.out.as_ref(),
                    args.seconds,
                    args.video,
                    args.quality.as_deref(),
                    !args.no_relay,
                    json,
                    identity,
                )
            } else {
                cmd_get(socket, &args.ticket, args.out.as_ref(), json, identity)
            }
        }
        Command::Gateway(GatewayCmd::Start) => cmd_gateway_start(socket, identity, json),
        Command::Gateway(GatewayCmd::Stop) => finish(call(socket, &rpc::GatewayStop {}, identity, false)?, json),
        Command::Provider(ProviderCmd::Start { root }) => {
            finish(call(socket, &rpc::ProviderStart { root }, identity, false)?, json)
        }
        Command::Provider(ProviderCmd::Stop) => finish(call(socket, &rpc::ProviderStop {}, identity, false)?, json),
        Command::Fetch(args) => cmd_fetch(socket, &args.url, args.out.as_ref(), identity, &args.prefer, json),
        Command::Web(WebCmd::Open { target }) => cmd_web_open(socket, &target, identity, json),
        Command::Recv(args) => {
            if args.stream {
                let answer = AnswerArgs {
                    from: args.from,
                    out: args.out,
                    timeout: Duration::from_secs(args.wait.unwrap_or(120)),
                    duration: Duration::from_secs(args.seconds.unwrap_or(60)),
                    video: args.video,
                    quality: args.quality,
                    no_relay: args.no_relay,
                };
                cmd_answer(socket, &answer, json, identity)
            } else {
                cmd_recv(
                    socket,
                    args.out.as_ref(),
                    args.from.as_deref(),
                    args.since,
                    args.timeout,
                    json,
                    identity,
                )
            }
        }
        Command::Events(args) => cmd_events(socket, args.follow, args.after, args.event_type, json, identity),
        Command::Wait(args) => cmd_wait(socket, args, json, identity, cli.stdin_json),
        Command::Operation(OperationCmd::Wait { operation_id, timeout }) => {
            cmd_operation_wait(socket, operation_id, timeout, json, identity)
        }
        Command::Status => finish(call(socket, &rpc::DaemonStatus {}, identity, cli.stdin_json)?, json),
        Command::Request(command) => cmd_request(socket, command, identity, json, cli.stdin_json),
        Command::Doctor => cmd_doctor(socket, identity, json, cli.stdin_json),
        Command::Identity(IdentityCmd::List) => {
            let response = call(socket, &rpc::IdentityList {}, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            for item in ux::ok_result(response)?["identities"].as_array().into_iter().flatten() {
                let name = item["name"].as_str().unwrap_or("?");
                let id = item["id"].as_str().unwrap_or("?");
                let active = if item["active"] == true { "* " } else { "  " };
                if name == id {
                    println!("{active}{name}");
                } else {
                    println!("{active}{name}  (id {id})");
                }
            }
            Ok(())
        }
        Command::Identity(IdentityCmd::Rename { name }) => finish(
            call(
                socket,
                &rpc::IdentityRename { identity: None, name },
                identity,
                cli.stdin_json,
            )?,
            json,
        ),
        Command::Card(CardCmd::Send(args)) => cmd_card_send(socket, &args, json, identity),
        Command::Card(CardCmd::Wait { peer, card, timeout }) => {
            let target = peer
                .as_deref()
                .map(|peer| ux::resolve_peer(socket, identity, peer))
                .transpose()?;
            let peers = ux::all_peers(socket, identity);
            let from = target
                .as_ref()
                .map_or(Answerer::Anyone, |peer| Answerer::Peer(peer, &peers));
            let baseline = ux::latest_cursor(socket, identity);
            // An answer can come before this command runs. The compose card
            // is different: it stands in the chat, and only its next tap is
            // of interest.
            let earlier = match card.as_deref() {
                Some(id) if id != "compose" => {
                    let events = ux::message_events(socket, identity, None)?;
                    let taken = ux::Taken::load(socket, identity);
                    events
                        .into_iter()
                        .find(|event| is_answer(event, &from, Some(id)) && !taken.has(event))
                }
                _ => None,
            };
            let event = match earlier {
                Some(event) => Some(event),
                None => ux::wait_message(socket, identity, baseline, timeout, |event| {
                    is_answer(event, &from, card.as_deref())
                })?,
            };
            print_answer(socket, identity, target.as_ref(), card.as_deref(), event, timeout, json)
        }
        Command::Tag(TagCmd::List) => {
            let response = call(socket, &rpc::TagList {}, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let tags = ux::ok_result(response)?["tags"].as_array().cloned().unwrap_or_default();
            if tags.is_empty() {
                eprintln!("no tags yet (add one with `idfon tag add bob Work`)");
            }
            for tag in tags {
                let mut hides = Vec::new();
                if tag["hide_presence"] == true {
                    hides.push("presence");
                }
                if tag["hide_photo"] == true {
                    hides.push("photo");
                }
                println!(
                    "{}  {} contact(s){}",
                    tag["name"].as_str().unwrap_or("?"),
                    tag["count"].as_u64().unwrap_or(0),
                    if hides.is_empty() {
                        String::new()
                    } else {
                        format!("  hides: {}", hides.join(", "))
                    }
                );
            }
            Ok(())
        }
        Command::Tag(TagCmd::Add { peer, tag }) => finish(
            call(
                socket,
                &rpc::PeerUpdate {
                    peer,
                    add_tag: Some(tag),
                    ..Default::default()
                },
                identity,
                cli.stdin_json,
            )?,
            json,
        ),
        Command::Tag(TagCmd::Remove { peer, tag }) => finish(
            call(
                socket,
                &rpc::PeerUpdate {
                    peer,
                    remove_tag: Some(tag),
                    ..Default::default()
                },
                identity,
                cli.stdin_json,
            )?,
            json,
        ),
        Command::Tag(TagCmd::Set {
            name,
            hide_presence,
            show_presence,
            hide_photo,
            show_photo,
        }) => finish(
            call(
                socket,
                &rpc::TagSet {
                    name,
                    hide_presence: if hide_presence {
                        Some(true)
                    } else if show_presence {
                        Some(false)
                    } else {
                        None
                    },
                    hide_photo: if hide_photo {
                        Some(true)
                    } else if show_photo {
                        Some(false)
                    } else {
                        None
                    },
                },
                identity,
                cli.stdin_json,
            )?,
            json,
        ),
        Command::Tag(TagCmd::Rename { name, to }) => finish(
            call(socket, &rpc::TagRename { name, to }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Tag(TagCmd::Delete { name }) => {
            finish(call(socket, &rpc::TagDelete { name }, identity, cli.stdin_json)?, json)
        }
        Command::Visibility(args) => {
            let response = if args.presence.is_none() && args.photo.is_none() {
                call(socket, &rpc::VisibilityGet {}, identity, cli.stdin_json)?
            } else {
                call(
                    socket,
                    &rpc::VisibilitySet {
                        presence: args.presence.as_deref().map(|value| value == "on"),
                        photo: args.photo.as_deref().map(|value| value == "on"),
                    },
                    identity,
                    cli.stdin_json,
                )?
            };
            if json || !response.ok {
                return finish(response, json);
            }
            let visibility = &ux::ok_result(response)?["visibility"];
            let word = |value: &serde_json::Value| if value == true { "shown" } else { "hidden" };
            println!("presence: {}", word(&visibility["presence"]));
            println!("photo: {}", word(&visibility["photo"]));
            Ok(())
        }
        Command::Peer(PeerCmd::List) => {
            let response = call(socket, &rpc::PeerList {}, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let peers = ux::ok_result(response)?["peers"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if peers.is_empty() {
                eprintln!("no contacts yet (add one with `idfon peer add carol.vcf`)");
            }
            for peer in peers {
                println!(
                    "{}  {}",
                    peer["name"].as_str().unwrap_or("?"),
                    peer["id"].as_str().unwrap_or("?").chars().take(12).collect::<String>()
                );
            }
            Ok(())
        }
        Command::Peer(PeerCmd::Add {
            peer_ref,
            account_id,
            name,
            endpoint_id,
            endpoint_addr,
            call_mode,
            mcp_ticket,
            device_set,
        }) => {
            // One `add` for every way a contact travels: a .vcf card, an
            // add link (idfon://add, or a short link that stands for one), a
            // contact card or MCP contact ticket as JSON, or explicit fields.
            let resolved;
            let mut input = peer_ref.as_deref().unwrap_or_default();
            if is_short_link(input) {
                resolved = resolve_short_link(socket, input)?;
                input = &resolved;
            }
            let is_card = input == "-"
                || input.to_ascii_lowercase().ends_with(".vcf")
                || std::fs::read_to_string(input).is_ok_and(|text| text.contains("BEGIN:VCARD"));
            if is_card {
                return cmd_contact_import(socket, identity, Some(input), name, json);
            }
            let params = if is_add_link(input) {
                let link = idfon_protocol::vcf::add_link_from_str(input).map_err(io::Error::other)?;
                rpc::PeerAdd {
                    name: name.or_else(|| link.contact.label.clone()),
                    contact_ticket: Some(link.contact),
                    // An invite or QR code's token: they add you back once
                    // the greeting below reaches them.
                    swap: link.swap,
                    ..Default::default()
                }
            } else if let Some(card) = contact_card_json(input) {
                rpc::PeerAdd {
                    name: name.or_else(|| card.label.clone()),
                    contact_ticket: Some(card),
                    ..Default::default()
                }
            } else if input.trim_start().starts_with('{') && mcp_ticket.is_none() {
                rpc::PeerAdd {
                    name,
                    mcp_ticket: Some(input.to_owned()),
                    ..Default::default()
                }
            } else {
                let explicit = [&account_id, &endpoint_id, &endpoint_addr, &mcp_ticket];
                if !cli.stdin_json && explicit.iter().all(|flag| flag.is_none()) && !is_peer_id(input) {
                    return Err(io::Error::other(format!(
                        "{input:?} is not a contact card, link or ticket: `idfon peer add` takes a .vcf file, an idfon://add or https://idfon.net/c/ link, \
                         a ticket, or a 64-digit peer id"
                    )));
                }
                rpc::PeerAdd {
                    id: account_id.or_else(|| peer_ref.clone()),
                    peer: peer_ref,
                    name,
                    endpoint_id,
                    endpoint_addr,
                    call_mode,
                    mcp_ticket,
                    device_set,
                    ..Default::default()
                }
            };
            let response = call(socket, &params, identity, cli.stdin_json)?;
            if response.ok {
                greet_if_swapped(socket, identity, &response)?;
            }
            print_added(response, json)
        }
        Command::Peer(PeerCmd::Update {
            peer_ref,
            name,
            endpoint_id,
            endpoint_addr,
            call_mode,
            aliases,
            device_set,
        }) => finish(
            call(
                socket,
                &rpc::PeerUpdate {
                    id: Some(peer_ref.clone()),
                    peer: peer_ref,
                    name,
                    endpoint_id,
                    endpoint_addr,
                    // Absent = keep: the daemon replaces aliases whenever the
                    // param is present (an empty list used to wipe them).
                    aliases: (!aliases.is_empty()).then_some(aliases),
                    call_mode,
                    device_set,
                    ..Default::default()
                },
                identity,
                cli.stdin_json,
            )?,
            json,
        ),
        Command::Peer(PeerCmd::Device { command }) => {
            let response = match command {
                PeerDeviceCmd::Add {
                    peer_ref,
                    endpoint_id,
                    endpoint_addr,
                    label,
                    device_class,
                    capabilities,
                } => call(
                    socket,
                    &rpc::PeerDeviceAdd {
                        peer: peer_ref,
                        endpoint_id,
                        endpoint_addr,
                        label,
                        device_class,
                        capabilities,
                    },
                    identity,
                    cli.stdin_json,
                )?,
                PeerDeviceCmd::Update {
                    peer_ref,
                    endpoint_id,
                    endpoint_addr,
                    label,
                    device_class,
                    capabilities,
                } => call(
                    socket,
                    &rpc::PeerDeviceUpdate {
                        peer: peer_ref,
                        endpoint_id,
                        endpoint_addr,
                        label,
                        device_class,
                        capabilities,
                    },
                    identity,
                    cli.stdin_json,
                )?,
                PeerDeviceCmd::Remove { peer_ref, endpoint_id } => call(
                    socket,
                    &rpc::PeerDeviceRemove {
                        peer: peer_ref,
                        endpoint_id,
                    },
                    identity,
                    cli.stdin_json,
                )?,
            };
            finish(response, json)
        }
        Command::Peer(PeerCmd::Remove { peer_ref }) => finish(
            call(socket, &rpc::PeerRemove { peer: peer_ref }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Peer(PeerCmd::Block { peer_ref, name }) => {
            let peer_id = ux::peer_key(socket, identity, &peer_ref)?.to_ascii_lowercase();
            let contact = ux::all_peers(socket, identity)
                .into_iter()
                .find(|peer| peer.id == peer_id);
            let name = name.or_else(|| contact.map(|peer| peer.name));
            let response = call(socket, &rpc::PeerBlock { peer_id, name }, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            println!("blocked {}: nothing they send reaches you", ux::peer_text(&peer_ref));
            Ok(())
        }
        Command::Peer(PeerCmd::Unblock { peer_ref }) => {
            let listed = ux::ok_result(call(socket, &rpc::PeerBlocked {}, identity, false)?)?;
            let peer_id = match ux::blocked_of(&peer_ref, listed["blocked"].as_array().map_or(&[][..], Vec::as_slice))?
            {
                Some(id) => id,
                None => ux::peer_key(socket, identity, &peer_ref)?.to_ascii_lowercase(),
            };
            let response = call(socket, &rpc::PeerUnblock { peer_id }, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let unblocked = ux::ok_result(response)?["unblocked"] == true;
            println!(
                "{} {}",
                ux::peer_text(&peer_ref),
                if unblocked { "unblocked" } else { "was not blocked" }
            );
            Ok(())
        }
        Command::Peer(PeerCmd::Blocked) => {
            let response = call(socket, &rpc::PeerBlocked {}, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let result = ux::ok_result(response)?;
            let blocked = result["blocked"].as_array().map_or(&[][..], Vec::as_slice);
            if blocked.is_empty() {
                println!("nobody is blocked");
            }
            for person in blocked {
                let id = person["peer_id"].as_str().unwrap_or("?");
                match person["name"].as_str() {
                    Some(name) => println!("{}  {id}", ux::peer_text(name)),
                    None => println!("{id}"),
                }
            }
            Ok(())
        }
        Command::Peer(PeerCmd::Resolve { peer_ref }) => finish(
            call(socket, &rpc::PeerResolve { peer: peer_ref }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Peer(PeerCmd::Show { peer_ref }) => finish(
            call(socket, &rpc::PeerShow { peer: peer_ref }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Peer(PeerCmd::Status { peer_ref }) => finish(
            call(socket, &rpc::PeerStatus { peer: peer_ref }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Room(command) => match command {
            RoomCmd::Create {
                room_name,
                id,
                name,
                members,
                capability_tickets,
                keep_call_open,
            } => {
                // A name that is nobody's made a room its messages can't leave.
                for member in &members {
                    ux::peer_key(socket, identity, member)?;
                }
                let params = rpc::RoomCreate {
                    id,
                    name: room_name.or(name),
                    members,
                    policies: keep_call_open
                        .then(|| ("close".into(), "never".into()))
                        .into_iter()
                        .collect(),
                    tickets: member_tickets(socket, identity, &capability_tickets)?,
                };
                let response = call(socket, &params, identity, cli.stdin_json)?;
                if json || !response.ok {
                    return finish(response, json);
                }
                let room = &ux::ok_result(response)?["room"];
                let others = room["members"].as_array().map_or(0, Vec::len);
                println!(
                    "created room {} (you + {others} other{})",
                    room["name"].as_str().or(room["id"].as_str()).unwrap_or("?"),
                    if others == 1 { "" } else { "s" }
                );
                Ok(())
            }
            RoomCmd::List => finish(call(socket, &rpc::RoomList {}, identity, cli.stdin_json)?, json),
            RoomCmd::Send {
                room,
                message,
                text,
                idempotency_key,
                capability_ticket,
                retries,
                delivery,
                endpoint_ids,
                device_class,
            } => {
                let params = rpc::RoomSend {
                    room: ux::resolve_room(socket, identity, &room)?,
                    text: message.or(text).unwrap_or_default(),
                    idempotency_key: idempotency_key.unwrap_or_else(|| unique("idfon-room")),
                    capability_ticket,
                    retries,
                    delivery: Some(delivery_policy(&delivery, endpoint_ids, device_class)),
                };
                let response = call(socket, &params, identity, cli.stdin_json)?;
                let result = match &response.body {
                    ResponseBody::Success { result, .. } => result.clone(),
                    ResponseBody::Failure { .. } => return finish(response, json),
                };
                let peers = ux::all_peers(socket, identity);
                let line = room_sent(&room, &result, &peers)?;
                if json {
                    return finish(response, json);
                }
                println!("{line}");
                Ok(())
            }
            RoomCmd::Add {
                room,
                members,
                capability_tickets,
            } => {
                let ids = members
                    .iter()
                    .map(|member| ux::peer_key(socket, identity, member))
                    .collect::<io::Result<Vec<_>>>()?;
                let params = rpc::RoomAdd {
                    room: ux::resolve_room(socket, identity, &room)?,
                    members: ids.clone(),
                    via_link: false,
                    tickets: member_tickets(socket, identity, &capability_tickets)?,
                };
                let response = call(socket, &params, identity, cli.stdin_json)?;
                if json || !response.ok {
                    return finish(response, json);
                }
                let added = &ux::ok_result(response)?["added"];
                println!("{}", room_added(&room, &members, &ids, added));
                Ok(())
            }
            RoomCmd::Remove { room, member } => {
                let params = rpc::RoomRemove {
                    room: ux::resolve_room(socket, identity, &room)?,
                    member: ux::peer_key(socket, identity, &member)?,
                };
                let response = call(socket, &params, identity, cli.stdin_json)?;
                if json || !response.ok {
                    return finish(response, json);
                }
                println!("{} is out of {}", ux::peer_text(&member), ux::peer_text(&room));
                Ok(())
            }
            RoomCmd::Leave { room } => {
                let params = rpc::RoomLeave {
                    room: ux::resolve_room(socket, identity, &room)?,
                };
                finish(call(socket, &params, identity, cli.stdin_json)?, json)
            }
            RoomCmd::Call { command } => {
                let stdin_json = cli.stdin_json;
                let resolve = |room: String| ux::resolve_room(socket, identity, &room);
                let response = match command {
                    RoomCallCmd::Join {
                        room,
                        ticket,
                        addr,
                        audio_codec,
                    } => call(
                        socket,
                        &rpc::RoomCallJoin {
                            room: resolve(room)?,
                            ticket,
                            addr,
                            audio_codec,
                        },
                        identity,
                        stdin_json,
                    )?,
                    RoomCallCmd::Leave { room } => {
                        let room = resolve(room)?;
                        call(socket, &rpc::RoomCallLeave { room }, identity, stdin_json)?
                    }
                    RoomCallCmd::Status { room } => {
                        let room = resolve(room)?;
                        call(socket, &rpc::RoomCallStatus { room }, identity, stdin_json)?
                    }
                };
                finish(response, json)
            }
        },
        Command::Send(args) => {
            if args.stream {
                match (args.peer.as_deref(), args.list, args.stop.as_deref()) {
                    (Some(peer), false, None) => {
                        // 1:1 session-scoped stream to the peer; blocks until
                        // they hang up (or --seconds). No ticket exists.
                        let file = resolve_stream_file(args.file.as_ref())?;
                        let params = rpc::LiveDial {
                            peer: peer.to_owned(),
                            file,
                            video: args.video,
                            relay: !args.no_relay,
                            seconds: args.seconds,
                            delivery: Some(delivery_policy(
                                &args.delivery,
                                args.endpoint_ids.clone(),
                                args.device_class.clone(),
                            )),
                        };
                        let response = call_plain(socket, &params, identity)?;
                        if !response.ok {
                            return Err(request_error(&response));
                        }
                        if json {
                            println!("{}", serde_json::to_string(&response).map_err(io::Error::other)?);
                        } else {
                            let held = result_str(&response, "held_ms");
                            println!("streamed to {peer} for {held} ms");
                        }
                        Ok(())
                    }
                    (None, true, _) => finish(call(socket, &rpc::LiveList {}, identity, cli.stdin_json)?, json),
                    (None, false, Some(id)) => {
                        let response = call_plain(socket, &rpc::LiveStop { id: id.to_owned() }, identity)?;
                        if !response.ok {
                            return Err(request_error(&response));
                        }
                        if json {
                            println!("{}", serde_json::to_string(&response).map_err(io::Error::other)?);
                        } else {
                            println!("stopped {}", result_str(&response, "id"));
                        }
                        Ok(())
                    }
                    (None, false, None) => {
                        // Broadcast publish: prints the live ticket.
                        if args.video {
                            let file = resolve_stream_file(args.file.as_ref())?;
                            let params = rpc::LivePublish {
                                file,
                                video: true,
                                relay: !args.no_relay,
                                name: args.name.clone(),
                                ..Default::default()
                            };
                            let response = call_plain(socket, &params, identity)?;
                            if !response.ok {
                                return Err(request_error(&response));
                            }
                            if json {
                                println!("{}", serde_json::to_string(&response).map_err(io::Error::other)?);
                                return Ok(());
                            }
                            println!("{}", result_str(&response, "ticket"));
                            return Ok(());
                        }
                        let file = resolve_stream_file(args.file.as_ref())?;
                        let params = rpc::LivePublish {
                            file,
                            loop_playback: args.loop_playback,
                            relay: !args.no_relay,
                            name: args.name.clone(),
                            ..Default::default()
                        };
                        let response = call_plain(socket, &params, identity)?;
                        if !response.ok {
                            return Err(request_error(&response));
                        }
                        if json {
                            println!("{}", serde_json::to_string(&response).map_err(io::Error::other)?);
                            return Ok(());
                        }
                        println!("{}", result_str(&response, "ticket"));
                        Ok(())
                    }
                    _ => Err(io::Error::other("--list/--stop cannot be combined with a PEER")),
                }
            } else {
                let Some(peer) = args.peer.as_deref() else {
                    return Err(io::Error::other(
                        "PEER required without --stream (broadcast publish is send --stream)",
                    ));
                };
                send_payload(socket, cli.stdin_json, &args, peer, json, identity)
            }
        }
        Command::Operation(OperationCmd::Get { operation_id }) => finish(
            call(
                socket,
                &rpc::OperationGet {
                    operation_id,
                    timeout_ms: None,
                },
                identity,
                cli.stdin_json,
            )?,
            json,
        ),
        Command::Operation(OperationCmd::Cancel { operation_id }) => finish(
            call(socket, &rpc::OperationCancel { operation_id }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Access(AccessCmd::Check {
            peer,
            capability,
            subject,
            capability_flag,
        }) => {
            let reference = peer
                .or(subject)
                .ok_or_else(|| io::Error::other("usage: idfon access check PEER [CAPABILITY]"))?;
            let capability = capability.or(capability_flag).unwrap_or_else(|| "message.send".into());
            let response = call(
                socket,
                &rpc::AccessCheck {
                    peer: Some(ux::peer_key(socket, identity, &reference)?),
                    capability: Some(capability.clone()),
                },
                identity,
                cli.stdin_json,
            )?;
            if matches!(&response.body, ResponseBody::Success { result, .. } if result["allowed"] == false) {
                note_unknown_capability(&capability);
            }
            if json || !response.ok {
                return finish(response, json);
            }
            let allowed = ux::ok_result(response)?["allowed"] == true;
            println!(
                "{}: {capability} is {}",
                reference,
                if allowed { "allowed" } else { "not allowed" }
            );
            Ok(())
        }
        Command::Access(AccessCmd::Grant {
            peer,
            capabilities,
            custom,
            subject,
            capability_flag,
        }) => {
            let reference = peer
                .or(subject)
                .ok_or_else(|| io::Error::other("usage: idfon access grant PEER [CAPABILITY...]"))?;
            let mut capabilities: Vec<String> = capabilities.into_iter().chain(capability_flag).collect();
            if capabilities.is_empty() {
                capabilities = vec!["message.send".into(), "message.receive".into()];
            }
            if !custom {
                // Before the first grant: all of them, or none.
                capabilities
                    .iter()
                    .try_for_each(|name| known_capability(name))
                    .map_err(io::Error::other)?;
            }
            let key = ux::peer_key(socket, identity, &reference)?;
            let mut grants = Vec::new();
            for capability in &capabilities {
                let response = call(
                    socket,
                    &rpc::AccessGrant {
                        peer: key.clone(),
                        capability: capability.clone(),
                    },
                    identity,
                    cli.stdin_json,
                )?;
                let result = ux::ok_result(response)?;
                if !json {
                    println!("granted {capability} for {reference}");
                }
                grants.push(result);
            }
            if json {
                return print_result(json!({"peer": reference, "grants": grants}));
            }
            Ok(())
        }
        Command::Access(AccessCmd::List { peer }) => {
            let key = peer
                .as_deref()
                .map(|reference| ux::peer_key(socket, identity, reference))
                .transpose()?;
            let response = call(socket, &rpc::AccessList { peer: key }, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let lines = ux::access_lines(&ux::ok_result(response)?, ux::unix_now());
            if lines.is_empty() {
                match &peer {
                    Some(reference) => println!("nothing was granted to {} yet", ux::peer_text(reference)),
                    None => println!("nothing was granted to anyone yet"),
                }
            }
            for line in lines {
                println!("{line}");
            }
            Ok(())
        }
        Command::Access(AccessCmd::Revoke { peer, capabilities }) => {
            let key = ux::peer_key(socket, identity, &peer)?;
            // Before the first: a mistyped name would say "revoked" and
            // leave the right one standing.
            let unknown: Vec<&String> = capabilities
                .iter()
                .filter(|name| known_capability(name).is_err())
                .collect();
            if !unknown.is_empty() {
                let list = access_of(socket, identity, &key)?;
                let held = |name: &str| {
                    ["grants", "revoked"].iter().any(|part| {
                        list[*part]
                            .as_array()
                            .is_some_and(|rows| rows.iter().any(|row| row["capability"] == name))
                    })
                };
                if let Some(name) = unknown.into_iter().find(|name| !held(name)) {
                    return Err(io::Error::other(format!(
                        "{peer} has no capability {name:?}, so nothing was revoked; `idfon access list {peer}` \
                         shows what they have"
                    )));
                }
            }
            let mut revoked = Vec::new();
            for capability in &capabilities {
                let request = rpc::AccessRevoke {
                    peer: key.clone(),
                    capability: capability.clone(),
                };
                let result = ux::ok_result(call(socket, &request, identity, cli.stdin_json)?)?;
                let granted = result["granted"] == true;
                if !json {
                    println!(
                        "revoked {capability} for {}{}",
                        ux::peer_text(&peer),
                        if granted {
                            ""
                        } else {
                            " (they didn't have it; no ticket or group gives it now)"
                        }
                    );
                }
                revoked.push(json!({"capability": capability, "granted": granted}));
            }
            if json {
                return print_result(json!({"peer": peer, "revoked": revoked}));
            }
            Ok(())
        }
        Command::Mcp(McpCmd::Server) => {
            let mut globals = Vec::new();
            if let Some(profile) = &cli.profile {
                globals.extend(["--profile".to_owned(), profile.clone()]);
            }
            if let Some(socket) = &cli.socket {
                globals.extend(["--socket".to_owned(), socket.clone()]);
            }
            if let Some(identity) = identity {
                globals.extend(["--identity".to_owned(), identity.to_owned()]);
            }
            let files = mcp_files::Files::from_settings(mcp_files::Daemon {
                socket: socket.to_owned(),
                identity: identity.map(str::to_owned),
            });
            mcp_server::serve(globals, files)
        }
        Command::Skill => {
            if json {
                return print_result(json!({"text": SKILL}));
            }
            print!("{SKILL}");
            Ok(())
        }
        Command::Ask(args) => cmd_ask(socket, &args, json, identity),
        Command::Mcp(McpCmd::Listen { to }) => finish(
            call(socket, &rpc::McpListen { peer: to }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Mcp(McpCmd::Configure { command }) => finish(
            call(socket, &rpc::McpConfigure { command }, identity, cli.stdin_json)?,
            json,
        ),
        Command::Access(AccessCmd::Ticket(args)) => {
            let reference = args
                .peer
                .or(args.subject)
                .ok_or_else(|| io::Error::other("usage: idfon access ticket PEER [--expires 30d]"))?;
            let capability = args.capability.unwrap_or_else(|| "message.receive".into());
            note_unknown_capability(&capability);
            let peer = ux::peer_key(socket, identity, &reference)?;
            // Revoked beats every ticket: this one would do nothing.
            let revoked = access_of(socket, identity, &peer).is_ok_and(|list| {
                list["revoked"]
                    .as_array()
                    .is_some_and(|rows| rows.iter().any(|row| row["capability"] == capability.as_str()))
            });
            if revoked {
                eprintln!(
                    "note: you revoked {capability} for {reference}, so this ticket does nothing until \
                     `idfon access grant {reference} {capability}`"
                );
            }
            let params = rpc::AccessTicket {
                peer,
                capabilities: vec![capability],
                expires_at: args.expires,
                conversation: args.conversation,
                path_scope: args.path_scope,
            };
            let response = call(socket, &params, identity, cli.stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            match &ux::ok_result(response)?["ticket"] {
                Value::String(ticket) => println!("{ticket}"),
                other => println!("{other}"),
            }
            Ok(())
        }
        Command::Config(ConfigCmd::Path) => {
            let profile = PROFILE.get().cloned().flatten();
            let rows = [
                ("home", idfon_config::paths::home()),
                ("config", idfon_config::paths::config_file()),
                ("data", idfon_config::paths::data_dir(profile.as_deref())),
                ("socket", std::path::PathBuf::from(socket)),
            ];
            if json {
                let map: serde_json::Map<String, Value> = rows
                    .iter()
                    .map(|(name, path)| (name.to_string(), json!(path.display().to_string())))
                    .collect();
                print_result(Value::Object(map))?;
            } else {
                for (name, path) in rows {
                    println!("{name:<7}{}", path.display());
                }
            }
            Ok(())
        }
        Command::Config(ConfigCmd::Set { key, value }) => {
            // The approver is kept by id: a name can be given to another
            // contact later, by `idfon mcp server`'s tools among others.
            let is_approver = idfon_config::find(&key).is_some_and(|setting| setting.env == "IDFON_ASK_PEER");
            let value = if is_approver && !mcp_files::is_id(&value) {
                let peer = ux::resolve_peer(socket, identity, &value)?;
                eprintln!("{} is {}", peer.name, peer.id);
                if !can_ask(socket, identity, &peer.id)? {
                    eprintln!("note: {}", cannot_ask(&peer.id));
                }
                peer.id
            } else {
                value
            };
            let path = idfon_config::set(&key, &value).map_err(io::Error::other)?;
            let setting = idfon_config::find(&key).expect("set validated the key");
            note_config_overrides(setting);
            if json {
                return print_result(
                    json!({"key": setting.key, "env": setting.env, "file": path.display().to_string()}),
                );
            }
            println!("set {} in {}", setting.key, path.display());
            Ok(())
        }
        Command::Config(ConfigCmd::Unset { key }) => {
            let path = idfon_config::unset(&key).map_err(io::Error::other)?;
            let setting = idfon_config::find(&key).expect("unset validated the key");
            note_config_overrides(setting);
            if json {
                return print_result(
                    json!({"key": setting.key, "env": setting.env, "file": path.display().to_string()}),
                );
            }
            println!("removed {} from {}", setting.key, path.display());
            Ok(())
        }
        Command::Config(ConfigCmd::Show) => {
            let mut rows = Vec::new();
            for setting in idfon_config::SETTINGS {
                let (value, source) = idfon_config::lookup(setting.env);
                let shown = match (&value, setting.secret) {
                    (Some(_), true) => "********".to_owned(),
                    (Some(value), false) => value.clone(),
                    (None, _) => "-".to_owned(),
                };
                let source = match source {
                    idfon_config::Source::Env => "env",
                    idfon_config::Source::File => "config",
                    idfon_config::Source::Unset => "unset",
                };
                rows.push((setting, shown, source));
            }
            if json {
                let list: Vec<Value> = rows
                    .iter()
                    .map(|(setting, shown, source)| {
                        json!({"key": setting.key, "env": setting.env, "value": shown, "source": source, "help": setting.help})
                    })
                    .collect();
                print_result(json!({"settings": list}))?;
            } else {
                println!(
                    "# {}  (env vars override it)",
                    idfon_config::paths::config_file().display()
                );
                for (setting, shown, source) in rows {
                    println!("{:<22} {:<28} {:<6} {}", setting.key, shown, source, setting.env);
                }
            }
            Ok(())
        }
        Command::Inbox(args) => ux::cmd_inbox(
            socket,
            identity,
            args.from.as_deref(),
            args.limit,
            args.follow,
            args.new,
            json,
        ),
        Command::Live(command) => match command {
            LiveCmd::Publish {
                file,
                loop_playback,
                video,
                name,
                no_relay,
            } => {
                let params = rpc::LivePublish {
                    file: ux::daemon_path(&file)?,
                    loop_playback,
                    video,
                    relay: !no_relay,
                    name,
                };
                let response = call_plain(socket, &params, identity)?;
                if json || !response.ok {
                    return finish(response, json);
                }
                let result = ux::ok_result(response)?;
                println!("{}", result["ticket"].as_str().unwrap_or_default());
                eprintln!(
                    "broadcasting as {} (stop with `idfon live stop {}`)",
                    result["id"].as_str().unwrap_or("?"),
                    result["id"].as_str().unwrap_or("ID")
                );
                Ok(())
            }
            LiveCmd::List => {
                let response = call_plain(socket, &rpc::LiveList {}, identity)?;
                if json || !response.ok {
                    return finish(response, json);
                }
                let result = ux::ok_result(response)?;
                let publishers = result["publishers"].as_array().cloned().unwrap_or_default();
                if publishers.is_empty() {
                    eprintln!("no broadcasts running");
                }
                for publisher in publishers {
                    println!(
                        "{}  {}  {}",
                        publisher["id"].as_str().unwrap_or("?"),
                        publisher["kind"].as_str().unwrap_or("?"),
                        publisher["ticket"].as_str().unwrap_or("")
                    );
                }
                Ok(())
            }
            LiveCmd::Stop { id } => {
                let response = call_plain(socket, &rpc::LiveStop { id: id.clone() }, identity)?;
                if json || !response.ok {
                    return finish(response, json);
                }
                println!("stopped {id}");
                Ok(())
            }
            LiveCmd::Watch {
                ticket,
                out,
                duration,
                video,
                quality,
                no_relay,
            } => cmd_listen(
                socket,
                &ticket,
                out.as_ref(),
                Some(ux::ceil_secs(duration)),
                video,
                quality.as_deref(),
                !no_relay,
                json,
                identity,
            ),
        },
        Command::Call(args) => {
            let file = match args.file.as_deref() {
                Some(path) if path != "-" => ux::daemon_path(path)?,
                other => resolve_stream_file(other.map(str::to_owned).as_ref())?,
            };
            let params = rpc::LiveDial {
                peer: args.peer.clone(),
                file,
                video: false,
                relay: !args.no_relay,
                seconds: args.duration.map(ux::ceil_secs),
                delivery: Some(DeliveryPolicy::default()),
            };
            let response = call_plain(socket, &params, identity)?;
            if json || !response.ok {
                return finish(response, json);
            }
            println!(
                "call with {} ended after {} ms",
                args.peer,
                result_str(&response, "held_ms")
            );
            Ok(())
        }
        Command::Answer(args) => cmd_answer(socket, &args, json, identity),
        Command::Rpc { method, params } => {
            let params: Value = match params.as_deref() {
                None => json!({}),
                Some("-") => serde_json::from_reader(io::stdin()).map_err(io::Error::other)?,
                Some(text) => serde_json::from_str(text)
                    .map_err(|error| io::Error::other(format!("params must be JSON: {error}")))?,
            };
            let response = call_raw(socket, &method, params, identity)?;
            if json || !response.ok {
                return finish(response, json);
            }
            println!("{}", serde_json::to_string_pretty(&response).map_err(io::Error::other)?);
            Ok(())
        }
    }
}

/// Exports a vCard 3.0 card (`contact.export`): this identity's own, or the
/// saved peer REF's. The daemon decides what the card's address carries
/// (relay URL only in `relay-gate` builds; `direct` keeps our IPs).
fn cmd_contact_export(
    socket: &str,
    identity: Option<&str>,
    peer_ref: Option<&str>,
    direct: bool,
    out: Option<&str>,
    json: bool,
) -> io::Result<()> {
    let method = rpc::ContactExport {
        peer: peer_ref.map(str::to_owned),
        direct,
        swap: false,
    };
    let result = ux::ok_result(call(socket, &method, identity, false)?)?;
    let vcard = result["vcard"]
        .as_str()
        .ok_or_else(|| io::Error::other("contact.export returned no vcard"))?
        .to_owned();
    if let Some(path) = out {
        std::fs::write(path, &vcard).map_err(|error| cannot("write", path, error))?;
    }
    match (json, out) {
        (true, Some(path)) => print_result(json!({"out": path})),
        (true, None) => print_result(json!({"vcard": vcard})),
        (false, Some(_)) => Ok(()),
        (false, None) => {
            print!("{vcard}");
            Ok(())
        }
    }
}

/// Imports every idfon card in a vCard file as a peer (`peer.add` per card).
/// `name`: what to call the contact instead of what the card says
/// (`peer add carol.vcf --name Carol`).
fn cmd_contact_import(
    socket: &str,
    identity: Option<&str>,
    file: Option<&str>,
    name: Option<String>,
    json: bool,
) -> io::Result<()> {
    let text = match file {
        None | Some("-") => {
            String::from_utf8(read_stdin()?).map_err(|_| io::Error::other("stdin is not a vCard (not UTF-8)"))?
        }
        Some(path) => std::fs::read_to_string(path).map_err(|error| cannot("read", path, error))?,
    };
    // One envelope for the whole file under --json: `peer` is the first
    // contact added (as for a single `peer add`), `peers` all of them.
    let mut added = Vec::new();
    let links = vcard_add_links(&text).map_err(io::Error::other)?;
    if name.is_some() && links.len() > 1 {
        return Err(io::Error::other(format!(
            "that vCard holds {} contacts; add them without --name, then `idfon peer update PEER --name NAME`",
            links.len()
        )));
    }
    for link in links {
        let name = name.clone().or_else(|| link.contact.label.clone());
        let params = rpc::PeerAdd {
            contact_ticket: Some(link.contact),
            name,
            swap: link.swap,
            ..Default::default()
        };
        let response = call(socket, &params, identity, false)?;
        if response.ok {
            greet_if_swapped(socket, identity, &response)?;
        }
        let result = ux::ok_result(response)?;
        if !json {
            println!("added {}", result["peer"]["name"].as_str().unwrap_or("contact"));
        }
        added.push(result["peer"].clone());
    }
    if added.is_empty() {
        return Err(io::Error::other("no idfon contact in that vCard"));
    }
    if json {
        return print_result(json!({"peer": added[0], "peers": added}));
    }
    Ok(())
}

/// Prints a new invite to this identity's card for one person
/// (`contact.link {invite}`; idfon-core docs/protocol.md "Swap tokens").
/// `--json` prints the daemon's envelope: `{url, slug, expires}` (expires:
/// Unix seconds).
fn cmd_contact_invite(socket: &str, identity: Option<&str>, json: bool) -> io::Result<()> {
    let response = call_raw(socket, "contact.link", json!({"invite": true}), identity)?;
    if json || !response.ok {
        return finish(response, json);
    }
    let result = ux::ok_result(response)?;
    let url = result["url"]
        .as_str()
        .ok_or_else(|| io::Error::other("contact.link returned no url"))?;
    println!("{url}");
    Ok(())
}

/// After `peer.add` kept an invite or QR code's swap token (`swap: true`):
/// chat both ways with them (what their daemon grants you when the token
/// checks out, and what the apps grant on every add), then the first
/// message, which carries the token (the daemon attaches it) and your name,
/// so their daemon adds you back. An outbox item: it waits for them to come
/// online.
fn greet_if_swapped(socket: &str, identity: Option<&str>, response: &Response) -> io::Result<()> {
    let ResponseBody::Success { result, .. } = &response.body else {
        return Ok(());
    };
    if result["swap"].as_bool() != Some(true) {
        return Ok(());
    }
    let Some(peer) = result["peer"]["id"].as_str() else {
        return Ok(());
    };
    for capability in ["message.send", "message.receive"] {
        let grant = rpc::AccessGrant {
            peer: peer.to_owned(),
            capability: capability.to_owned(),
        };
        ux::ok_result(call_plain(socket, &grant, identity)?)?;
    }
    let name = call_plain(socket, &rpc::DaemonStatus {}, identity)
        .ok()
        .and_then(|status| ux::ok_result(status).ok())
        .and_then(|status| status["identity"]["name"].as_str().map(str::to_owned))
        .unwrap_or_default();
    let sent = call_plain(socket, &greeting(peer, &name), identity)?;
    if !sent.ok {
        return Err(request_error(&sent));
    }
    Ok(())
}

/// The greeting `greet_if_swapped` sends, as the apps word it.
fn greeting(peer: &str, name: &str) -> rpc::MessageSend {
    let name = name.trim();
    let text = if name.is_empty() {
        "Hi! I just added you.".to_owned()
    } else {
        format!("Hi, it's {name}. I just added you.")
    };
    rpc::MessageSend {
        peer: peer.to_owned(),
        text: Some(idfon_protocol::from::attach(name, &text)),
        idempotency_key: format!("greet-{peer}-{}", std::process::id()),
        conversation: None,
        context: None,
        capability_ticket: None,
        retries: None,
        delivery: None,
        durable: true,
    }
}

/// An add link: `idfon://add/…` or its universal form
/// `https://idfon.net/go/add/…`.
/// A contact card as JSON (what `status` prints as `contact_ticket`): an
/// object with `account_id`, `endpoint_id` and `endpoint_addr`. MCP tickets
/// (`transport` + `peer`) are not cards.
fn contact_card_json(input: &str) -> Option<idfon_protocol::ContactTicket> {
    let value: serde_json::Value = serde_json::from_str(input.trim()).ok()?;
    ["account_id", "endpoint_id", "endpoint_addr"]
        .iter()
        .all(|key| value.get(key).is_some())
        .then(|| serde_json::from_value(value).ok())
        .flatten()
}

fn is_add_link(input: &str) -> bool {
    let input = input.trim();
    input.starts_with("idfon://add/") || input.starts_with("https://idfon.net/go/add/")
}

/// A short public link: `https://idfon.net/c/<slug>`, or `/c/<slug>` on
/// another host (the configured edge, in tests). The daemon's
/// `contact.resolve` checks the origin and the slug before it fetches.
fn is_short_link(input: &str) -> bool {
    let input = input.trim().to_ascii_lowercase();
    let Some(rest) = input.strip_prefix("https://").or_else(|| input.strip_prefix("http://")) else {
        return false;
    };
    rest.split_once('/')
        .is_some_and(|(host, path)| !host.is_empty() && path.len() > "c/".len() && path.starts_with("c/"))
}

/// The add link (`idfon://add/…`) a short link stands for
/// (`contact.resolve`).
fn resolve_short_link(socket: &str, url: &str) -> io::Result<String> {
    let result = ux::ok_result(call_raw(socket, "contact.resolve", json!({"url": url.trim()}), None)?)?;
    result["link"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("contact.resolve returned no link"))
}

/// After a config change: who still wins over the file, and when it applies.
fn note_config_overrides(setting: &idfon_config::Setting) {
    if std::env::var(setting.env).is_ok_and(|value| !value.trim().is_empty()) {
        eprintln!(
            "note: {} is set in your environment and overrides the file",
            setting.env
        );
    }
    eprintln!("a running daemon reads the file at start: `idfon shutdown` to apply");
}

/// `added NAME`, or the envelope with `--json`, or the error.
fn print_added(response: Response, json: bool) -> io::Result<()> {
    if json || !response.ok {
        return finish(response, json);
    }
    let result = ux::ok_result(response)?;
    println!("added {}", result["peer"]["name"].as_str().unwrap_or("contact"));
    Ok(())
}

/// `idfon request …`: held messages from senders who aren't contacts
/// (idfon-core docs/protocol.md "Contact requests").
fn cmd_request(
    socket: &str,
    command: RequestCmd,
    identity: Option<&str>,
    json: bool,
    stdin_json: bool,
) -> io::Result<()> {
    match command {
        RequestCmd::List => {
            let response = call(socket, &rpc::RequestList {}, identity, stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let requests = ux::ok_result(response)?["requests"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if requests.is_empty() {
                eprintln!("no contact requests");
            }
            for request in requests {
                let messages = request["messages"].as_array().cloned().unwrap_or_default();
                println!(
                    "{}  from {}  {} message(s)",
                    request["request_id"].as_str().unwrap_or("?"),
                    request["peer_id"].as_str().unwrap_or("?"),
                    messages.len()
                );
                for message in messages {
                    let text = message["text"].as_str().unwrap_or_default();
                    let mut line: String = text.lines().next().unwrap_or_default().chars().take(80).collect();
                    if line.len() < text.len() {
                        line.push('…');
                    }
                    match message["conversation"].as_str() {
                        Some(room) => println!("  [{room}] {line}"),
                        None => println!("  {line}"),
                    }
                }
            }
            Ok(())
        }
        RequestCmd::Accept {
            request_id,
            name,
            conversation,
        } => {
            // A room name works as well as its id.
            let conversation = conversation.map(|room| ux::resolve_room(socket, identity, &room).unwrap_or(room));
            let response = call(
                socket,
                &rpc::RequestAccept {
                    request_id,
                    name,
                    conversation,
                },
                identity,
                stdin_json,
            )?;
            if json || !response.ok {
                return finish(response, json);
            }
            let result = ux::ok_result(response)?;
            println!(
                "added {} ({}); their messages are in your inbox",
                result["peer"]["name"].as_str().unwrap_or("?"),
                result["peer"]["id"].as_str().unwrap_or("?")
            );
            Ok(())
        }
        RequestCmd::Decline { request_id, block } => {
            let response = call(socket, &rpc::RequestDecline { request_id, block }, identity, stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            println!("{}", if block { "declined and blocked" } else { "declined" });
            Ok(())
        }
        RequestCmd::Unblock { peer_id } => {
            let response = call(socket, &rpc::RequestUnblock { peer_id }, identity, stdin_json)?;
            if json || !response.ok {
                return finish(response, json);
            }
            let unblocked = ux::ok_result(response)?["unblocked"] == true;
            println!("{}", if unblocked { "unblocked" } else { "was not blocked" });
            Ok(())
        }
    }
}

/// `idfon wait`: the daemon caps one `event.wait` (30 s by default, 5 min at
/// most) and then answers with no events, so wait in rounds until --timeout.
fn cmd_wait(socket: &str, args: WaitArgs, json: bool, identity: Option<&str>, stdin_json: bool) -> io::Result<()> {
    // Default: only events newer than now (an old match would return at once
    // and look like a fresh one).
    let mut after = args.after.or_else(|| ux::latest_cursor(socket, identity));
    let deadline = Instant::now() + args.timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let params = rpc::EventWait {
            after: after.clone(),
            event_type: args.event_type.clone(),
            timeout_ms: Some(remaining.as_millis().clamp(1, 300_000) as u64),
            ..Default::default()
        };
        let response = call(socket, &params, identity, stdin_json)?;
        let matched = match &response.body {
            ResponseBody::Success { result, .. } => {
                result["events"].as_array().is_some_and(|events| !events.is_empty())
            }
            ResponseBody::Failure { .. } => true,
        };
        // The next round looks on from where this one ended: from an old
        // cursor, a busy daemon's history moves on past it.
        if let ResponseBody::Success { result, .. } = &response.body {
            after = result["cursor"].as_str().map(str::to_owned).or(after);
        }
        // --stdin-json replaced the params (stdin is read once): one round.
        if matched || stdin_json || Instant::now() >= deadline {
            if !matched && !stdin_json {
                let what = args.event_type.as_deref().unwrap_or("event");
                return Err(timed_out(format!(
                    "no {what} within {}",
                    ux::human_duration(args.timeout)
                )));
            }
            return finish(response, json);
        }
    }
}

/// `idfon operation wait`: waits until the operation is terminal. The daemon
/// holds each `operation.wait` until the operation settles or `timeout_ms`
/// (capped at 5 minutes) passes, so longer deadlines take several rounds.
fn cmd_operation_wait(
    socket: &str,
    operation_id: String,
    timeout: Duration,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let mut client = connect_or_start_daemon(socket)?;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let request = request_for(
            &rpc::OperationWait {
                operation_id: operation_id.clone(),
                timeout_ms: Some(remaining.as_millis().clamp(1, 300_000) as u64),
            },
            identity,
        );
        let payload = encode_json(&request).map_err(io::Error::other)?;
        let round = Instant::now();
        let response = read_json(&mut client, &payload)?;
        let operation = match &response.body {
            ResponseBody::Success { result, .. } => result["operation"].clone(),
            ResponseBody::Failure { .. } => return finish(response, json),
        };
        let status = operation["status"].as_str().unwrap_or_default().to_owned();
        match status.as_str() {
            "delivered" => return finish(response, json),
            "failed" | "expired" | "cancelled" => {
                return Err(undelivered(
                    &format!("operation {operation_id} was not delivered"),
                    operation,
                ))
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Err(timed_out(format!(
                "operation {operation_id} is still {status} after {}",
                ux::human_duration(timeout)
            )));
        }
        // A round that came back early unsettled (a daemon that answers at
        // once) must not spin.
        if round.elapsed() < Duration::from_millis(100) {
            std::thread::sleep(Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())));
        }
    }
}

/// The operation behind a send, as it stands now.
fn operation_of(socket: &str, identity: Option<&str>, operation_id: &str) -> io::Result<Value> {
    let params = rpc::OperationGet {
        operation_id: operation_id.to_owned(),
        timeout_ms: None,
    };
    Ok(ux::ok_result(call_plain(socket, &params, identity)?)?["operation"].take())
}

/// The error for a send that ended without arriving: `what`, then why
/// (idfon-core `Operation::failure`). `--json` keeps the operation.
fn undelivered(what: &str, operation: Value) -> io::Error {
    let (code, why) = match (operation["status"].as_str(), operation["failure"].as_str()) {
        (Some("cancelled"), _) => (ErrorCode::Cancelled, "it was cancelled"),
        (_, Some("refused")) => (ErrorCode::Unauthorized, "their device refused it; ask them to add you"),
        (_, Some("peer_gone")) => (ErrorCode::InvalidRequest, "the contact was deleted"),
        (_, Some("update_required")) if operation["needs_update"] == "us" => (
            ErrorCode::UpdateRequired,
            "their idfon is newer than this one can talk to; update idfon here",
        ),
        (_, Some("update_required")) => (
            ErrorCode::UpdateRequired,
            "their idfon is too old for this one; they have to update it",
        ),
        (_, Some("too_old")) => (ErrorCode::PeerOffline, "they didn't come online in time"),
        _ => (
            ErrorCode::PeerOffline,
            "their device could not be reached; send it again once they are online",
        ),
    };
    failure_with(code, format!("{what}: {why}"), json!({"operation": operation}))
}

/// Waits for the message `keep` accepts, an answer to the send
/// `operation_id`. A send that ends undelivered ends the wait: no answer can
/// come. `None` is a delivered one nobody answered in time.
fn wait_reply(
    socket: &str,
    identity: Option<&str>,
    peer: &str,
    operation_id: &str,
    baseline: Option<String>,
    timeout: Duration,
    keep: impl Fn(&Value) -> bool,
) -> io::Result<Option<Value>> {
    let deadline = Instant::now() + timeout;
    let mut delivered = false;
    loop {
        // Look at the send every second until it has arrived.
        let left = deadline.saturating_duration_since(Instant::now());
        let round = if delivered {
            left
        } else {
            left.min(Duration::from_secs(1))
        };
        if let Some(event) = ux::wait_message(socket, identity, baseline.clone(), round, &keep)? {
            return Ok(Some(event));
        }
        if !delivered {
            let operation = operation_of(socket, identity, operation_id)?;
            match operation["status"].as_str().unwrap_or_default() {
                "delivered" => delivered = true,
                "failed" | "expired" | "cancelled" => {
                    return Err(undelivered(&format!("not delivered to {peer}"), operation))
                }
                status if Instant::now() >= deadline => {
                    return Err(timed_out(format!(
                        "not delivered to {peer} within {} (still {status}); \
                         `idfon operation wait {operation_id}` keeps waiting",
                        ux::human_duration(timeout)
                    )))
                }
                _ => {}
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
    }
}

/// `--capability-ticket PEER=TOKEN` flags as the tickets by account id.
fn member_tickets(
    socket: &str,
    identity: Option<&str>,
    flags: &[String],
) -> io::Result<std::collections::BTreeMap<String, String>> {
    flags
        .iter()
        .map(|flag| match flag.split_once('=') {
            Some((peer, token)) if !peer.is_empty() && !token.is_empty() => {
                Ok((ux::peer_key(socket, identity, peer)?, token.to_owned()))
            }
            _ => Err(io::Error::other(
                "--capability-ticket takes PEER=TOKEN, the member it is for and their ticket",
            )),
        })
        .collect()
}

/// What `room add` did, in a line: `ids` are the `members` asked for, `added`
/// the ids that were not in the group.
fn room_added(room: &str, members: &[String], ids: &[String], added: &Value) -> String {
    let is_new = |id: &String| added.as_array().is_some_and(|added| added.iter().any(|new| new == id));
    let names = |new: bool| {
        let names = members.iter().zip(ids).filter(|(_, id)| is_new(id) == new);
        names
            .map(|(name, _)| ux::peer_text(name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (new, there, room) = (names(true), names(false), ux::peer_text(room));
    match (new.is_empty(), there.is_empty()) {
        (false, true) => format!("added {new} to {room}"),
        (false, false) => format!("added {new} to {room}; already in it: {there}"),
        (true, _) => format!("already in {room}: {there}"),
    }
}

/// What `room send` did, in a line: the daemon has queued the message, one
/// operation per member (a large group's goes out as one). Queued for nobody
/// is an error.
fn room_sent(room: &str, result: &Value, peers: &[idfon_protocol::Peer]) -> io::Result<String> {
    let list = |key: &str| result[key].as_array().cloned().unwrap_or_default();
    let operations: Vec<String> = list("operation_ids")
        .iter()
        .filter_map(|id| id.as_str().map(str::to_owned))
        .collect();
    let failures: Vec<String> = list("failures")
        .iter()
        .map(|failure| {
            let name = ux::sender_name(peers, failure["peer"].as_str().unwrap_or("?"));
            format!("{name} ({})", failure["message"].as_str().unwrap_or("failed"))
        })
        .collect();
    if operations.is_empty() {
        let code = serde_json::from_value(result["failures"][0]["code"].clone()).unwrap_or(ErrorCode::InvalidRequest);
        let why = if failures.is_empty() {
            "it has no other members".to_owned()
        } else {
            failures.join(", ")
        };
        return Err(failure_with(code, format!("not sent to {room}: {why}"), result.clone()));
    }
    let who = match operations.len() {
        _ if result["transport"] == "gossip" => room.to_owned(),
        1 => format!("1 member of {room}"),
        count => format!("{count} members of {room}"),
    };
    let mut line = format!("queued for {who} ({})", operations.join(", "));
    if !failures.is_empty() {
        line.push_str(&format!("; not for {}", failures.join(", ")));
    }
    Ok(line)
}

/// The capabilities idfon checks. idfon-core exports the first group as
/// constants, and only names the rest where it uses them. Its daemon keeps a
/// grant for any name (docs/protocol.md), so a typo there would look granted.
const CAPABILITIES: &[idfon_protocol::Capability] = {
    use idfon_protocol::Capability;
    &[
        Capability::MessageSend,
        Capability::MessageReceive,
        Capability::VoiceMessageSend,
        Capability::VoiceMessageReceive,
        Capability::VoiceSpeak,
        Capability::LiveAudioPublish,
        Capability::LiveAudioSubscribe,
        Capability::RecordingFetch,
        Capability::RecordingRetain,
        Capability::McpTransport,
        Capability::RelayUse,
        Capability(std::borrow::Cow::Borrowed("live.video.publish")),
        Capability(std::borrow::Cow::Borrowed("resource.read")),
        Capability(std::borrow::Cow::Borrowed("screen.read")),
        Capability(std::borrow::Cow::Borrowed("screen.point")),
        Capability(std::borrow::Cow::Borrowed("agent.receive")),
    ]
};

fn known_capability(name: &str) -> Result<(), String> {
    if CAPABILITIES.iter().any(|known| known.0 == name) {
        return Ok(());
    }
    Err(format!(
        "idfon has no capability {name:?}, so nothing was granted; it knows {} \
         (--custom grants another program's own)",
        capability_names()
    ))
}

/// What one person may do, and what was taken back from them (`access.list`).
fn access_of(socket: &str, identity: Option<&str>, key: &str) -> io::Result<Value> {
    let request = rpc::AccessList {
        peer: Some(key.to_owned()),
    };
    ux::ok_result(call(socket, &request, identity, false)?)
}

fn capability_names() -> String {
    let names: Vec<&str> = CAPABILITIES.iter().map(|known| known.0.as_ref()).collect();
    names.join(", ")
}

/// For what takes any name: a mistyped one answered "not allowed", or made a
/// ticket that allows nothing.
fn note_unknown_capability(name: &str) {
    if known_capability(name).is_err() {
        eprintln!(
            "note: idfon has no capability {name:?} of its own; it knows {}",
            capability_names()
        );
    }
}

/// Prints a successful response (the envelope with `--json`, human text
/// otherwise); a failure becomes the error `main` reports.
fn finish(response: Response, json: bool) -> io::Result<()> {
    if !response.ok {
        return Err(request_error(&response));
    }
    if json {
        print_envelope(&response)
    } else {
        print_human(&response);
        Ok(())
    }
}

/// Binds the identity's loopback gateway and prints URL + token (or the full
/// envelope with `--json`).
fn cmd_gateway_start(socket: &str, identity: Option<&str>, json: bool) -> io::Result<()> {
    let response = call(socket, &rpc::GatewayStart::default(), identity, false)?;
    let result = match &response.body {
        ResponseBody::Success { result, .. } => result.clone(),
        _ => return finish(response, json),
    };
    if json {
        return finish(response, true);
    }
    println!("gateway {}", result["url"].as_str().unwrap_or_default());
    println!("token   {}", result["token"].as_str().unwrap_or_default());
    Ok(())
}

/// Fetches an `idfon://<account>/<path>` resource through the local gateway,
/// either to stdout or `--out FILE`.
fn cmd_fetch(
    socket: &str,
    url: &str,
    out: Option<&String>,
    identity: Option<&str>,
    prefer: &str,
    json: bool,
) -> io::Result<()> {
    use std::io::Write as _;

    let (account, path) = split_idfon_url(url)?;
    let params = rpc::GatewayStart {
        prefer: Some(prefer.to_owned()),
    };
    let response = call(socket, &params, identity, false)?;
    let result = match &response.body {
        ResponseBody::Success { result, .. } => result,
        _ => return Err(request_error(&response)),
    };
    let addr = result["addr"].as_str().unwrap_or_default();
    let token = result["token"].as_str().unwrap_or_default();
    let (status, body) = http_get(addr, &format!("/{account}{path}"), token)?;
    if status != 200 {
        return Err(io::Error::other(format!(
            "gateway returned {status}: {}",
            String::from_utf8_lossy(&body).trim()
        )));
    }
    if json {
        // stdout carries the envelope: text inline, anything else to a file.
        let mut result = json!({"url": url, "bytes": body.len()});
        match (out, String::from_utf8(body)) {
            (None, Ok(text)) => result["text"] = json!(text),
            (out, body) => {
                let body = body.map_or_else(|error| error.into_bytes(), String::into_bytes);
                let file = out_path(out, "fetch", "bin")?;
                std::fs::write(&file, &body).map_err(|error| cannot("write", &file, error))?;
                result["out"] = json!(file);
            }
        }
        return print_result(result);
    }
    match out {
        Some(file) => std::fs::write(file, &body).map_err(|error| cannot("write", file, error))?,
        None => io::stdout().write_all(&body).map_err(stdout_error)?,
    }
    Ok(())
}

/// An I/O error that names the file: `cannot write out.bin: Permission denied`.
fn cannot(action: &str, path: &str, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("cannot {action} {path}: {error}"))
}

/// Prints the public edge URL for `<ref>/<path>` via the daemon.
fn cmd_web_open(socket: &str, target: &str, identity: Option<&str>, json: bool) -> io::Result<()> {
    let (reference, path) = match target.split_once('/') {
        Some((reference, path)) => (reference.to_owned(), format!("/{path}")),
        None => (target.to_owned(), "/".to_owned()),
    };
    if reference.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "missing ref"));
    }
    let params = rpc::WebUrl { peer: reference, path };
    let response = call(socket, &params, identity, false)?;
    if json || !response.ok {
        return finish(response, json);
    }
    println!("{}", result_str(&response, "url"));
    Ok(())
}

/// Splits `idfon://<account>/<path>` into the account and a leading-slash path.
fn split_idfon_url(url: &str) -> io::Result<(String, String)> {
    let rest = url
        .strip_prefix("idfon://")
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "expected idfon://<account>/<path>"))?;
    let (account, path) = match rest.split_once('/') {
        Some((account, path)) => (account, format!("/{path}")),
        None => (rest, "/".to_string()),
    };
    if account.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "missing account"));
    }
    Ok((account.to_string(), path))
}

/// Minimal loopback HTTP/1.1 GET. The gateway answers with a known-length body
/// (hyper `Full`), so there is no chunked decoding to do.
fn http_get(addr: &str, path: &str, token: &str) -> io::Result<(u16, Vec<u8>)> {
    use std::io::{Read, Write};

    // The path goes into the request line as is: a space or a line break
    // would write headers, or a second request, with the gateway's token.
    if path.bytes().any(|byte| byte <= b' ' || byte == 0x7f) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a URL cannot hold spaces or line breaks; percent-encode them",
        ));
    }
    let mut stream = std::net::TcpStream::connect(addr)?;
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP response"))?;
    let status = String::from_utf8_lossy(&raw[..split])
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    Ok((status, raw[split..].to_vec()))
}

/// Serializes typed params and fills `identity` from `--identity` when the
/// params don't set it.
fn params_for<M: Method>(method: &M, identity: Option<&str>) -> Value {
    let mut params = serde_json::to_value(method).unwrap_or_else(|_| json!({}));
    if let (Some(identity), Some(object)) = (identity, params.as_object_mut()) {
        object.entry("identity").or_insert(Value::String(identity.into()));
    }
    params
}

/// A request for `method`, with `--identity` applied.
fn request_for<M: Method>(method: &M, identity: Option<&str>) -> Request {
    let mut request = Request::call("cli-1", method);
    request.params = params_for(method, identity);
    request
}

/// One RPC round trip with typed params, `--identity`, and the
/// `--stdin-json` escape hatch (replaces the params with stdin's JSON).
fn call<M: Method>(socket: &str, method: &M, identity: Option<&str>, stdin_json: bool) -> io::Result<Response> {
    let mut request = request_for(method, identity);
    if stdin_json {
        request.params = serde_json::from_reader(std::io::stdin()).map_err(io::Error::other)?;
        if let (Some(identity), Some(object)) = (identity, request.params.as_object_mut()) {
            object.entry("identity").or_insert(Value::String(identity.into()));
        }
    }
    let mut client = connect_or_start_daemon(socket)?;
    read_json(&mut client, &encode_json(&request).map_err(io::Error::other)?)
}

/// One RPC round trip with raw JSON params, for methods `rpc` has no typed
/// params for (`idfon rpc`, `contact.link`, `contact.resolve`); `--identity`
/// applies as for [`call`].
fn call_raw(socket: &str, method: &str, mut params: Value, identity: Option<&str>) -> io::Result<Response> {
    if let (Some(identity), Some(object)) = (identity, params.as_object_mut()) {
        object.entry("identity").or_insert(Value::String(identity.into()));
    }
    let request = Request {
        version: idfon_protocol::PROTOCOL_VERSION,
        id: "cli-1".into(),
        method: method.to_owned(),
        params,
    };
    let mut client = connect_or_start_daemon(socket)?;
    read_json(&mut client, &encode_json(&request).map_err(io::Error::other)?)
}

/// What to do next after a daemon error, for people and agents: one line
/// naming the command that helps, or `None` when the message says enough.
fn hint_for(method: &str, code: &ErrorCode, message: &str) -> Option<String> {
    let sends = matches!(method, "message.send" | "room.send" | "media.live.dial");
    Some(match code {
        ErrorCode::UnknownMethod => format!(
            "the running daemon has no `{method}`: check its spelling (idfon-core docs/protocol.md lists \
             the methods), or if the daemon is older than this CLI, run `idfon shutdown` and retry"
        ),
        ErrorCode::CapabilityDenied if message.contains("ticket") => {
            "the capability ticket is invalid or expired; ask whoever issued it for a new one".into()
        }
        ErrorCode::CapabilityDenied if sends => "you have no message.send grant for this contact: \
             `idfon access check PEER` shows what you may do, `idfon access grant PEER` adds it"
            .into(),
        ErrorCode::InvalidRequest
            if (sends || matches!(method, "live.answer" | "media.live.answer")) && message == "peer not found" =>
        {
            "`idfon peer list` shows your contacts (names are exact); `idfon peer add` adds one".into()
        }
        ErrorCode::InvalidRequest if message.contains("sending identity") => {
            "that contact is you; to ask yourself (`idfon ask`), add the idfon app on your phone \
             as a contact and ask it"
                .into()
        }
        ErrorCode::InvalidRequest if message.starts_with("no edge configured") => {
            "`idfon config set edge.url https://idfon.net`, then `idfon shutdown` so the daemon reads it".into()
        }
        ErrorCode::AmbiguousPeer => "more than one contact matches; use the id from `idfon peer list`".into(),
        ErrorCode::PeerOffline => "the contact isn't reachable right now; `idfon peer status PEER` shows their \
             connection, or try again later"
            .into(),
        ErrorCode::CursorTooOld => "that cursor is not in the kept history; run it again without --after".into(),
        _ => return None,
    })
}

/// `call` without `--stdin-json`, for internal steps of a command.
fn call_plain<M: Method>(socket: &str, method: &M, identity: Option<&str>) -> io::Result<Response> {
    call(socket, method, identity, false)
}

/// Builds a delivery policy from the `--delivery`, `--endpoint-id` and
/// `--device-class` flags (clap restricts `mode` to the three values).
fn delivery_policy(mode: &str, endpoint_ids: Vec<String>, device_class: Option<String>) -> DeliveryPolicy {
    DeliveryPolicy {
        mode: match mode {
            "one" => DeliveryMode::One,
            "all" => DeliveryMode::All,
            _ => DeliveryMode::Failover,
        },
        endpoint_ids,
        device_class,
    }
}

/// `--out` as an absolute path (the daemon, which writes some of these files,
/// runs in another folder), or a fresh temp file ([`unique`]) `idfon-<tag>-….<ext>`.
fn out_path(out: Option<&String>, tag: &str, ext: &str) -> io::Result<String> {
    let path = match out {
        Some(path) => std::path::absolute(path).map_err(|error| cannot("write", path, error))?,
        None => env::temp_dir().join(format!("{}.{ext}", unique(&format!("idfon-{tag}")))),
    };
    Ok(path.display().to_string())
}

fn cmd_doctor(socket: &str, identity: Option<&str>, json: bool, stdin_json: bool) -> io::Result<()> {
    let status_result = &ux::ok_result(call(socket, &rpc::DaemonStatus {}, identity, stdin_json)?)?;
    let peers_result = &ux::ok_result(call(socket, &rpc::PeerList {}, identity, stdin_json)?)?;
    let local = status_result
        .get("identity")
        .and_then(|v| v.get("endpoint_id"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let mut checks = Vec::new();
    for peer in peers_result
        .get("peers")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let name = peer.get("name").and_then(Value::as_str).unwrap_or("?");
        let id = peer.get("id").and_then(Value::as_str).unwrap_or("");
        let endpoint = peer.get("endpoint_id").and_then(Value::as_str).unwrap_or("");
        // A contact's endpoint is its own key (a single-key node: an agent
        // holder, the edge) or one its signed device set names (the daemon
        // keeps only sets it verified, and takes endpoints only from them).
        let single_key = !id.is_empty() && id == endpoint;
        let device_set = peer.get("device_set").and_then(Value::as_str).is_some();
        checks.push(json!({
            "name": name,
            "peer_id": id,
            "endpoint_id": endpoint,
            "endpoint_signed": single_key || device_set,
            "single_key": single_key,
        }));
    }
    let result = json!({"local_endpoint_id": local, "peers": checks});
    if json {
        print_result(result)?;
    } else {
        println!("local endpoint: {}", if local.is_empty() { "(missing)" } else { local });
        for check in &checks {
            println!(
                "channel {}: endpoint={} peer_id={} {}",
                check["name"],
                check["endpoint_id"],
                check["peer_id"],
                if check["single_key"] == true {
                    "OK (its own key)"
                } else if check["endpoint_signed"] == true {
                    "OK (signed device)"
                } else {
                    "UNSIGNED"
                }
            );
        }
    }
    Ok(())
}

fn cmd_events(
    socket: &str,
    follow: bool,
    after: Option<String>,
    event_type: Option<String>,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    let request = request_for(
        &rpc::EventList {
            follow,
            after,
            event_type,
            ..Default::default()
        },
        identity,
    );
    let mut client = connect_or_start_daemon(socket)?;
    let payload = encode_json(&request).map_err(io::Error::other)?;
    let mut response = read_json(&mut client, &payload)?;
    if follow {
        loop {
            // Such as an --after the daemon doesn't know.
            if !response.ok {
                return finish(response, json);
            }
            print_events(&response)?;
            response = client
                .next_response()
                .map_err(io::Error::other)?
                .json()
                .map_err(io::Error::other)?;
        }
    }
    finish(response, json)
}

fn read_json(client: &mut Client, payload: &[u8]) -> io::Result<Response> {
    client
        .request(payload)
        .map_err(io::Error::other)?
        .json()
        .map_err(io::Error::other)
}

fn print_events(response: &Response) -> io::Result<()> {
    if let idfon_protocol::ResponseBody::Success { result, .. } = &response.body {
        if let Some(events) = result.get("events").and_then(Value::as_array) {
            for event in events {
                println!("{}", serde_json::to_string(event).map_err(io::Error::other)?);
            }
        }
    }
    Ok(())
}

fn print_human(response: &Response) {
    let ResponseBody::Success { result, .. } = &response.body else {
        return;
    };
    if response.id != "cli-1" {
        return;
    }
    if let Some(ready) = result.get("ready").and_then(serde_json::Value::as_bool) {
        let identity = result
            .get("identity")
            .and_then(|identity| identity.get("name"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or("none");
        println!(
            "{}: {}, identity: {}",
            response.id,
            if ready { "ready" } else { "not ready" },
            identity
        );
    } else {
        println!("{}", serde_json::to_string_pretty(result).unwrap_or_default());
    }
}

/// Chunk size for CLI data transfer: bytes per `media.resource.put`/`fetch`
/// call. The JSON array encoding expands ~3-4x, so this stays safely inside
/// the 1 MB IPC frame limit.
const CHUNK: usize = 200_000;

fn generated_resource_id() -> String {
    unique("data")
}

/// On macOS with Idfon.app installed, the app hosts the default profile's
/// daemon in-process (one endpoint per device: calls and blobs ride the
/// identity endpoints). Start it headless (no window, no Dock icon; it idles
/// out like idfond) and connect. `None` falls back to spawning idfond: not
/// macOS, a custom socket or relay flags (the app uses its own settings), the
/// app not installed, `IDFON_NO_APP=1`, or the app not serving in time.
fn start_mac_app(socket: &str) -> Option<Client> {
    if !cfg!(target_os = "macos")
        || idfon_config::get("IDFON_NO_APP").is_some_and(|value| value == "1")
        || RELAY_ARGS.get().is_some_and(|args| !args.is_empty())
    {
        return None;
    }
    let profile = PROFILE.get().cloned().flatten();
    if profile.is_some() || Path::new(socket) != idfon_config::paths::socket(None) {
        return None;
    }
    let launched = StdCommand::new("/usr/bin/open")
        .args(["-g", "-j", "-b", "com.idfon.mac", "--args", "-headless"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !launched {
        return None;
    }
    // App launch plus the daemon's store open: slower than a bare idfond.
    Client::connect_with_retry(socket, Duration::from_secs(20)).ok()
}

/// Connects to the daemon, auto-starting idfond if nothing is listening.
/// The daemon is left running after the CLI exits (dockerd-style shared
/// daemon, not one daemon per command), but shuts itself down after
/// DAEMON_IDLE_EXIT_SECS with no connected clients; the next command
/// restarts it. IDFON_IDLE_EXIT_SECS=0 disables the idle exit.
/// IDFON_NO_AUTOSTART=1 never starts or restarts a daemon: a script that
/// runs its own idfond polls it without racing a second one onto its data dir.
fn connect_or_start_daemon(socket: &str) -> io::Result<Client> {
    match Client::connect(socket) {
        Ok(client) => restart_if_stale(socket, client),
        Err(ClientError::Connect(_)) if autostart_disabled() => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no daemon is listening on {socket} (IDFON_NO_AUTOSTART=1: start idfond first)"),
        )),
        Err(ClientError::Connect(_)) => start_daemon(socket),
        Err(other) => Err(io::Error::other(other.to_string())),
    }
}

fn autostart_disabled() -> bool {
    idfon_config::flag("IDFON_NO_AUTOSTART") == Some(true)
}

/// Checked once per CLI run: the first connection only.
// carried-state: scope=launch, ends=process exit; restart_if_stale sets it at the first connection, so later connections in the same run skip the check
static FRESHNESS_CHECKED: OnceLock<()> = OnceLock::new();

/// Restarts a daemon this CLI autostarted whose code changed on disk since
/// it started (a rebuild or an upgrade), as long as no other client is
/// connected; otherwise keeps `client`. An app's in-process daemon, a daemon
/// a script started, and a busy one are never restarted.
fn restart_if_stale(socket: &str, mut client: Client) -> io::Result<Client> {
    if FRESHNESS_CHECKED.set(()).is_err() || autostart_disabled() {
        return Ok(client);
    }
    let request = Request::call("cli-fresh", &rpc::DaemonStatus {});
    let Ok(payload) = encode_json(&request) else {
        return Ok(client);
    };
    let Ok(response) = read_json(&mut client, &payload) else {
        return Ok(client);
    };
    let ResponseBody::Success { result, .. } = &response.body else {
        return Ok(client);
    };
    let restartable = result["host"] == "idfond" && result["autostarted"] == true;
    if !restartable || result["build"]["stale"] != true {
        return Ok(client);
    }
    // Busy: another client, or broadcasts a restart would cut.
    let broadcasting = encode_json(&Request::call("cli-fresh", &rpc::LiveList {}))
        .ok()
        .and_then(|payload| read_json(&mut client, &payload).ok())
        .and_then(|response| match response.body {
            ResponseBody::Success { result, .. } => Some(result),
            _ => None,
        })
        .is_some_and(|result| result["publishers"].as_array().is_some_and(|list| !list.is_empty()));
    if result["clients"].as_u64().unwrap_or(u64::MAX) > 1 || broadcasting {
        eprintln!(
            "hint: the daemon runs older code than is on disk but is busy; it restarts after it \
             idles out, or now with `idfon shutdown`"
        );
        return Ok(client);
    }
    let shutdown = Request::call("cli-restart", &rpc::DaemonShutdown {});
    if let Ok(payload) = encode_json(&shutdown) {
        let _ = read_json(&mut client, &payload);
    }
    drop(client);
    let deadline = std::time::Instant::now() + DAEMON_START_TIMEOUT;
    while Client::connect(socket).is_ok() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    eprintln!("idfon: restarted the daemon (its code changed on disk)");
    start_daemon(socket)
}

/// Starts the daemon for `socket` (the mac app, else idfond) and connects.
fn start_daemon(socket: &str) -> io::Result<Client> {
    if let Some(client) = start_mac_app(socket) {
        return Ok(client);
    }
    {
        match find_daemon_binary() {
            Some(daemon) => {
                let run_dir = Path::new(socket)
                    .parent()
                    .map(|dir| dir.to_path_buf())
                    .unwrap_or_default();
                let _ = std::fs::create_dir_all(&run_dir);
                // The profile's own socket: idfond picks the profile's
                // durable data dir (the one the apps use too). A custom
                // --socket keeps its data next to it, as before.
                let profile = PROFILE.get().cloned().flatten();
                let profile_socket = idfon_config::paths::socket(profile.as_deref());
                let location: Vec<String> = if Path::new(socket) == profile_socket {
                    match profile {
                        Some(name) => vec!["--profile".into(), name],
                        None => vec![],
                    }
                } else {
                    vec![
                        "--socket".into(),
                        socket.into(),
                        "--data-dir".into(),
                        run_dir.to_string_lossy().into_owned(),
                    ]
                };
                // Capture the daemon's stderr (its eprintln diagnostics and
                // the shared subscriber's stderr sink) so a CLI-spawned
                // daemon is not a logging black hole.
                let daemon_log = run_dir.join("idfond.log");
                // Two attempts: a just-killed daemon may still be dying
                // (lock/socket still held), so the first spawn can lose.
                let mut last_error = None;
                for _ in 0..2 {
                    let stderr = std::fs::File::create(&daemon_log)
                        .map(Stdio::from)
                        .unwrap_or_else(|_| Stdio::null());
                    let mut command = StdCommand::new(&daemon);
                    command.args(&location);
                    // A group of its own: Ctrl-C on the command that started
                    // the daemon must not take it down for everyone else.
                    #[cfg(unix)]
                    std::os::unix::process::CommandExt::process_group(&mut command, 0);
                    command.args(RELAY_ARGS.get().into_iter().flatten());
                    let spawned = command
                        // Marks it disposable: `restart_if_stale` may
                        // restart it after a rebuild.
                        .env("IDFON_AUTOSTARTED", "1")
                        .env(
                            "IDFON_IDLE_EXIT_SECS",
                            if *KEEP_ALIVE.get().unwrap_or(&false) {
                                "0".to_string()
                            } else {
                                idfon_config::get("IDFON_IDLE_EXIT_SECS")
                                    .unwrap_or_else(|| DAEMON_IDLE_EXIT_SECS.into())
                            },
                        )
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(stderr)
                        .spawn();
                    match spawned {
                        Err(error) => {
                            return Err(io::Error::other(format!(
                                "failed to start daemon at {}: {error}",
                                daemon.display()
                            )));
                        }
                        Ok(_) => match Client::connect_with_retry(socket, DAEMON_START_TIMEOUT) {
                            Ok(client) => return Ok(client),
                            Err(error) => last_error = Some(error),
                        },
                    }
                }
                Err(io::Error::other(format!(
                    "daemon unavailable; tried to start idfond automatically: {}{}",
                    last_error.expect("at least one connect attempt"),
                    daemon_log_reason(&daemon_log)
                )))
            }
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "daemon unavailable and idfond not found (install it or add it to PATH)",
            )),
        }
    }
}

/// Why an auto-started daemon exited, from the last line of its log, with a
/// fix for the common case: no relay configured (idfon-core has no default).
fn daemon_log_reason(log: &std::path::Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let Some(last) = text.lines().rev().map(str::trim).find(|line| !line.is_empty()) else {
        return String::new();
    };
    let mut reason = format!("\nidfond: {last}");
    if text.contains("no relay configured") {
        reason.push_str(
            "\nhint: idfon config set relay.urls \
             https://relay.idfon.net:8443,https://icn.relay.idfon.net,https://ewr.relay.idfon.net \
             (idfon's relays), or none for direct paths only",
        );
    }
    reason
}

/// Infers a mime type from the file extension for common audio/video types.
fn guess_mime(path: &str) -> Option<String> {
    let ext = std::path::Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    Some(
        match ext.as_str() {
            "mp4" | "m4v" | "cmfv" => "video/mp4",
            "webm" => "video/webm",
            "mkv" => "video/x-matroska",
            "mov" => "video/quicktime",
            "ts" | "m2ts" | "mts" => "video/mp2t",
            "avi" => "video/x-msvideo",
            "opus" => "audio/opus",
            "ogg" => "audio/ogg",
            "wav" => "audio/wav",
            "mp3" => "audio/mpeg",
            _ => return None,
        }
        .to_string(),
    )
}

fn response_bytes(result: &Value) -> io::Result<Vec<u8>> {
    result
        .get("bytes")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|value| value.as_u64().unwrap_or(0) as u8)
                .collect::<Vec<u8>>()
        })
        .ok_or_else(|| io::Error::other("response missing bytes"))
}

/// Reads stdin/FILE and stores it with the daemon (chunked when larger than
/// one frame). Returns the final daemon response (finish/one-shot), whose
/// result carries `blob_ticket`, `size_bytes`, and `content_hash`.
fn put_data(
    socket: &str,
    file: Option<&String>,
    resource_id: Option<String>,
    mime: Option<&String>,
    identity: Option<&str>,
) -> io::Result<Response> {
    let data = match file {
        Some(path) => std::fs::read(path).map_err(|error| cannot("read", path, error))?,
        None => read_stdin()?,
    };
    let resource_id = resource_id.unwrap_or_else(generated_resource_id);
    let mime = mime.cloned().or_else(|| file.and_then(|path| guess_mime(path)));
    let put = |chunk: &[u8], append: bool, finish: bool, more: bool| {
        let params = rpc::BlobPut {
            resource_id: resource_id.clone(),
            bytes: chunk.to_vec(),
            append,
            finish,
            // Without it the first chunk is also kept as a file of its own.
            more,
            mime: mime.clone(),
        };
        call_plain(socket, &params, identity)
    };
    let mut response = None;
    let mut offset = 0;
    while offset < data.len() || response.is_none() {
        let end = (offset + CHUNK).min(data.len());
        response = Some(put(&data[offset..end], offset > 0, false, end < data.len())?);
        offset = end;
        if offset >= data.len() {
            break;
        }
    }
    if offset > CHUNK {
        response = Some(put(&[], false, true, false)?);
    }
    let response = response.expect("at least one request");
    if !response.ok {
        return Err(request_error(&response));
    }
    Ok(response)
}

fn result_str(response: &Response, key: &str) -> String {
    match &response.body {
        ResponseBody::Success { result, .. } => match result.get(key) {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            Some(Value::Bool(flag)) => flag.to_string(),
            _ => String::new(),
        },
        _ => String::new(),
    }
}

fn result_usize(response: &Response, key: &str) -> usize {
    match &response.body {
        ResponseBody::Success { result, .. } => {
            result.get(key).and_then(serde_json::Value::as_u64).unwrap_or(0) as usize
        }
        _ => 0,
    }
}

/// A failed daemon response as the error `main` reports (message and hint).
fn request_error(response: &Response) -> io::Error {
    io::Error::other(Failure(response.clone(), None))
}

/// A failure the CLI found in an answer that succeeded, with that answer.
fn failure_with(code: ErrorCode, message: String, result: Value) -> io::Error {
    let mut envelope = failure_envelope(&command_name(), code, message);
    if let ResponseBody::Failure { error, .. } = &mut envelope.body {
        error.retryable = error.code == ErrorCode::PeerOffline;
    }
    io::Error::other(Failure(envelope, Some(result)))
}

/// `error` with `prefix` before its message, its code kept.
fn prefixed(prefix: &str, error: io::Error) -> io::Error {
    let kind = error.kind();
    match error.downcast::<Failure>() {
        Ok(Failure(mut response, result)) => {
            if let ResponseBody::Failure { error, .. } = &mut response.body {
                error.message = format!("{prefix}{}", error.message);
            }
            io::Error::other(Failure(response, result))
        }
        Err(error) => io::Error::new(kind, format!("{prefix}{error}")),
    }
}

/// `<prefix>-<nanoseconds>-<process id>`: a name nothing else uses. The time
/// alone isn't one: commands that start together can read the same clock, and
/// the daemon refuses the second message under a key.
fn unique(prefix: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock before epoch");
    unique_at(prefix, now, std::process::id())
}

fn unique_at(prefix: &str, now: Duration, process: u32) -> String {
    format!("{prefix}-{}-{process}", now.as_nanos())
}

fn cmd_put(
    socket: &str,
    file: Option<&String>,
    resource_id: Option<String>,
    mime: Option<&String>,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    let response = put_data(socket, file, resource_id, mime, identity)?;
    if json {
        println!("{}", serde_json::to_string(&response).map_err(io::Error::other)?);
        return Ok(());
    }
    println!("{}", result_str(&response, "blob_ticket"));
    Ok(())
}

/// `idfon get TICKET`: streams the blob to stdout (or --out FILE) in chunks.
/// With `--json` and no --out it goes to a temp file the envelope names.
fn cmd_get(socket: &str, ticket: &str, out: Option<&String>, json: bool, identity: Option<&str>) -> io::Result<()> {
    let spill = match out {
        None if json => Some(out_path(None, "get", "bin")?),
        _ => None,
    };
    let out = out.or(spill.as_ref());
    let mut bytes = 0;
    fetch_to(socket, ticket, out, identity, &mut bytes)?;
    if json {
        print_result(json!({"ticket": ticket, "out": out, "bytes": bytes}))?;
    }
    Ok(())
}

/// Streams the blob to stdout or a file in slices, counting them in `written`.
/// The file is made, or emptied, when the first slice is here: a ticket that
/// doesn't download leaves what `out` held.
fn fetch_to(
    socket: &str,
    ticket: &str,
    out: Option<&String>,
    identity: Option<&str>,
    written: &mut usize,
) -> io::Result<()> {
    let resource_id = generated_resource_id();
    let mut writer: Option<Box<dyn std::io::Write>> = None;
    let named = |error: io::Error| match out {
        Some(path) => cannot("write", path, error),
        None => stdout_error(error),
    };
    loop {
        let params = rpc::BlobGet {
            resource_id: resource_id.clone(),
            blob_ticket: ticket.to_owned(),
            offset: Some(*written as u64),
            length: Some(CHUNK as u64),
        };
        let response = call_plain(socket, &params, identity)?;
        if !response.ok {
            return Err(request_error(&response));
        }
        let (bytes, total_size) = match &response.body {
            ResponseBody::Success { result, .. } => (
                response_bytes(result)?,
                result
                    .get("total_size")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as usize,
            ),
            _ => return Err(io::Error::other("unexpected response")),
        };
        let writer = match &mut writer {
            Some(writer) => writer,
            None => writer.insert(match out {
                Some(path) => Box::new(io::BufWriter::new(std::fs::File::create(path).map_err(named)?)),
                None => Box::new(io::stdout().lock()),
            }),
        };
        writer.write_all(&bytes).map_err(named)?;
        *written += bytes.len();
        if *written >= total_size {
            return writer.flush().map_err(named);
        }
        if bytes.is_empty() {
            return Err(io::Error::other("fetch stalled: empty chunk"));
        }
    }
}

fn cmd_card_send(socket: &str, args: &CardSendArgs, json: bool, identity: Option<&str>) -> io::Result<()> {
    let id = args.id.clone().unwrap_or_else(|| unique("card"));
    let mut actions = Vec::new();
    for spec in &args.actions {
        let (action, title) = card::split_pair(spec).map_err(io::Error::other)?;
        let mut item = json!({"id": action, "title": title});
        if args.danger.contains(&action) {
            item["role"] = json!("destructive");
        }
        actions.push(item);
    }
    let mut fields = Vec::new();
    for spec in &args.fields {
        let (field, label) = card::split_pair(spec).map_err(io::Error::other)?;
        fields.push(json!({"id": field, "label": label}));
    }
    let mut body = json!({"kind": args.kind, "id": id, "title": args.title});
    if let Some(subtitle) = &args.subtitle {
        body["subtitle"] = json!(subtitle);
    }
    if let Some(glyph) = &args.glyph {
        body["glyph"] = json!(glyph);
    }
    if let Some(url) = &args.url {
        body["detailURL"] = json!(url);
    }
    if !actions.is_empty() {
        body["actions"] = Value::Array(actions);
    }
    if !fields.is_empty() {
        body["fields"] = Value::Array(fields);
    }
    if args.sheet {
        body["slot"] = json!("sheet");
    }
    let target = ux::resolve_peer(socket, identity, &args.peer)?;
    let baseline = args.wait.then(|| ux::latest_cursor(socket, identity)).flatten();
    let params = rpc::MessageSend {
        peer: args.peer.clone(),
        text: Some(card::card_envelope(&body)),
        idempotency_key: format!("{id}-{}", std::process::id()),
        conversation: None,
        context: None,
        capability_ticket: None,
        retries: None,
        delivery: None,
        durable: false,
    };
    let response = call_plain(socket, &params, identity)?;
    if !response.ok {
        return Err(request_error(&response));
    }
    let operation_id = result_str(&response, "operation_id");
    if !args.wait {
        if json {
            return print_result(json!({
                "card": id,
                "peer": target.name,
                "operation_id": operation_id,
                "status": "queued",
            }));
        }
        println!(
            "queued card {id} for {}; {}",
            target.name,
            delivery_check(&operation_id)
        );
        return Ok(());
    }
    let peers = ux::all_peers(socket, identity);
    let event = wait_reply(
        socket,
        identity,
        &target.name,
        &operation_id,
        baseline,
        args.timeout,
        |event| is_answer(event, &Answerer::Peer(&target, &peers), Some(&id)),
    )?;
    print_answer(socket, identity, Some(&target), Some(&id), event, args.timeout, json)
}

/// Said with a send that is only queued.
fn delivery_check(operation_id: &str) -> String {
    format!("`idfon operation wait {operation_id}` waits until it is delivered")
}

/// Whose answer to a card counts.
enum Answerer<'a> {
    Anyone,
    /// The contact: its id, or any endpoint it is known by that isn't the id
    /// of another of these contacts.
    Peer(&'a idfon_protocol::Peer, &'a [idfon_protocol::Peer]),
    /// The holder of this id's key: a message's `peer_id` is its signer.
    Id(&'a str),
}

impl Answerer<'_> {
    fn is(&self, sender: &str) -> bool {
        match self {
            Self::Anyone => true,
            Self::Peer(peer, peers) => ux::peer_matches(peers, peer, sender),
            Self::Id(id) => *id == sender,
        }
    }
}

/// Whether a message is an `IDFON-UI-ACTION/1` from `from` to `card_id` (any
/// card if `None`).
fn is_answer(event: &Value, from: &Answerer, card_id: Option<&str>) -> bool {
    let data = &event["data"];
    from.is(data["peer_id"].as_str().unwrap_or(""))
        && card::parse_answer(data["text"].as_str().unwrap_or(""))
            .is_some_and(|answer| card_id.is_none_or(|id| answer.card == id))
}

/// Prints the answer [`is_answer`] found: `bob chose yes` plus one
/// `field=value` line per typed field (`--json`: card, action, values, peer).
/// `None` is the error for no answer in time.
fn print_answer(
    socket: &str,
    identity: Option<&str>,
    target: Option<&idfon_protocol::Peer>,
    card_id: Option<&str>,
    event: Option<Value>,
    timeout: Duration,
    json: bool,
) -> io::Result<()> {
    let Some(event) = event else {
        let keep_waiting = match (target, card_id) {
            (Some(peer), Some(card)) => format!("; keep waiting with `idfon card wait {} --card {card}`", peer.name),
            _ => String::new(),
        };
        return Err(timed_out(format!(
            "no answer within {}{keep_waiting}",
            ux::human_duration(timeout)
        )));
    };
    let answer = card::parse_answer(event["data"]["text"].as_str().unwrap_or("")).expect("matched an answer");
    let peer = event["data"]["peer_id"].as_str().unwrap_or_default().to_owned();
    // `card wait` won't give it again.
    ux::Taken::load(socket, identity).add(&event);
    if json {
        return print_result(
            json!({"peer": peer, "card": answer.card, "action": answer.action, "values": answer.values}),
        );
    }
    let who = target.map(|peer| peer.name.clone()).unwrap_or(peer);
    println!(
        "{who} chose {} (card {})",
        ux::peer_text(&answer.action),
        ux::peer_text(&answer.card)
    );
    for (field, value) in &answer.values {
        println!(
            "{}={}",
            ux::peer_text(field),
            ux::peer_text(value.as_str().unwrap_or_default())
        );
    }
    Ok(())
}

/// A yes/no question for one contact.
struct Ask<'a> {
    question: &'a str,
    detail: Option<&'a str>,
    allow: &'a str,
    deny: &'a str,
    timeout: Duration,
    /// Count only an answer signed by the contact's own id, not by any
    /// endpoint it is known by.
    exact: bool,
    /// Print no progress.
    quiet: bool,
}

/// How an [`Ask`] ended; `rang`: their phone was asleep and was rung.
enum AskAnswer {
    Allowed { card: String, rang: bool },
    Denied,
    None { rang: bool },
}

/// `idfon ask`: a yes/no card to the decider, then their answer. Allowed is
/// exit 0; denied, no answer (the card is then marked expired, so a late tap
/// does nothing) or any error is non-zero. Only the decider's own answer to
/// this card counts.
fn cmd_ask(socket: &str, args: &AskArgs, json: bool, identity: Option<&str>) -> io::Result<()> {
    let decider = args
        .to
        .clone()
        .or_else(|| idfon_config::get("IDFON_ASK_PEER"))
        .ok_or_else(|| {
            io::Error::other(
                "no one to ask: pass --to PEER, or set a default with `idfon config set ask.peer PEER` \
                 (a contact, such as the idfon app on your phone)",
            )
        })?;
    let target = ux::resolve_peer(socket, identity, &decider)?;
    let ask = Ask {
        question: &args.question,
        detail: args.detail.as_deref(),
        allow: &args.allow,
        deny: &args.deny,
        timeout: args.timeout,
        exact: false,
        quiet: json,
    };
    // Only Allow succeeds. With --json a deny is a `capability_denied` failure
    // and no answer a `timeout` one; the message says whether it rang.
    match ask_peer(socket, identity, &target, &ask)? {
        AskAnswer::Allowed { card, rang } => {
            if json {
                return print_result(json!({"allowed": true, "peer": target.name, "card": card, "rang": rang}));
            }
            println!("allowed by {}", target.name);
            Ok(())
        }
        answer => Err(not_allowed(&answer, &target.name, args.timeout)),
    }
}

/// The approval an `idfon mcp server` tool call waits for (`mcp_files`).
/// Prints nothing: stdout is the MCP channel. Ok only for an Allow.
fn ask_for_tool(
    socket: &str,
    identity: Option<&str>,
    target: &idfon_protocol::Peer,
    question: &str,
    detail: &str,
    timeout: Duration,
) -> io::Result<()> {
    let ask = Ask {
        question,
        detail: Some(detail),
        allow: "Allow",
        deny: "Deny",
        timeout,
        exact: true,
        quiet: true,
    };
    // Not `report`'s hint: that is for the CLI's own stderr.
    if !can_ask(socket, identity, &target.id)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("nobody was asked: {}", cannot_ask(&target.id)),
        ));
    }
    match ask_peer(socket, identity, target, &ask)? {
        AskAnswer::Allowed { .. } => Ok(()),
        answer => Err(not_allowed(&answer, &target.name, timeout)),
    }
}

/// Whether a question can reach the contact with this id and its answer can
/// come back.
fn can_ask(socket: &str, identity: Option<&str>, peer: &str) -> io::Result<bool> {
    for capability in ["message.send", "message.receive"] {
        let check = rpc::AccessCheck {
            peer: Some(peer.to_owned()),
            capability: Some(capability.to_owned()),
        };
        if ux::ok_result(call_plain(socket, &check, identity)?)?["allowed"] != true {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Names the contact by id: its name is the contact's own words, and this is
/// a command to copy.
fn cannot_ask(peer: &str) -> String {
    format!(
        "this computer and the approving contact may not message each other yet; \
         `idfon access grant {peer}` in a terminal allows it"
    )
}

fn not_allowed(answer: &AskAnswer, name: &str, timeout: Duration) -> io::Error {
    let rang = match answer {
        AskAnswer::None { rang } => *rang,
        _ => return io::Error::new(io::ErrorKind::PermissionDenied, format!("denied by {name}")),
    };
    let rang_note = if rang { " (their phone was asleep; it rang)" } else { "" };
    timed_out(format!(
        "no answer from {name} within {}{rang_note}; treat it as no",
        ux::human_duration(timeout)
    ))
}

fn ask_peer(socket: &str, identity: Option<&str>, target: &idfon_protocol::Peer, ask: &Ask) -> io::Result<AskAnswer> {
    let id = unique("ask");
    // `kind: "ask"`: the phone shows it as a notification with Allow/Deny
    // that answers from the lock screen (idfon-core docs/chat-envelopes.md).
    let mut body = json!({
        "kind": "ask",
        "id": id,
        "title": ask.question,
        "glyph": "checkmark.shield",
        "actions": [{"id": "allow", "title": ask.allow}, {"id": "deny", "title": ask.deny}],
    });
    if let Some(detail) = ask.detail {
        body["subtitle"] = json!(detail);
    }
    let send = |body: &Value, attempt: &str| {
        call_plain(
            socket,
            &rpc::MessageSend {
                peer: target.id.clone(),
                text: Some(card::card_envelope(body)),
                idempotency_key: format!("{id}-{attempt}"),
                conversation: None,
                context: None,
                capability_ticket: None,
                retries: None,
                delivery: None,
                // An outbox item: a phone that is asleep gets it when it
                // wakes (the doorbell below), not never.
                durable: true,
            },
            identity,
        )
    };
    let baseline = ux::latest_cursor(socket, identity);
    let response = send(&body, "ask")?;
    if !response.ok {
        return Err(request_error(&response));
    }
    let operation_id = result_str(&response, "operation_id");
    let rang = ring_if_waiting(socket, identity, target, &operation_id, ask.quiet);
    if !ask.quiet {
        eprintln!(
            "asked {}; waiting up to {}...",
            target.name,
            ux::human_duration(ask.timeout)
        );
    }
    let peers = ux::all_peers(socket, identity);
    let from = if ask.exact {
        Answerer::Id(&target.id)
    } else {
        Answerer::Peer(target, &peers)
    };
    let answer = ux::wait_message(socket, identity, baseline, ask.timeout, |event| {
        is_answer(event, &from, Some(&id))
    })?
    .and_then(|event| card::parse_answer(event["data"]["text"].as_str().unwrap_or("")));
    if answer.is_none() {
        // A card their phone never got is called off, so it can't turn up
        // later asking for an answer nobody waits for; one it got is marked
        // expired (the phone removes its notification).
        let delivered = call_plain(
            socket,
            &rpc::OperationGet {
                operation_id: operation_id.clone(),
                timeout_ms: None,
            },
            identity,
        )
        .ok()
        .and_then(|response| ux::ok_result(response).ok())
        .is_some_and(|result| result["operation"]["status"] == "delivered");
        let called_off = !delivered
            && call_plain(
                socket,
                &rpc::OperationCancel {
                    operation_id: operation_id.clone(),
                },
                identity,
            )
            .is_ok_and(|response| response.ok);
        if !called_off {
            let mut expired = body.clone();
            expired.as_object_mut().expect("card is an object").remove("actions");
            expired["subtitle"] = json!(format!("Expired: no answer within {}", ux::human_duration(ask.timeout)));
            let _ = send(&expired, "expired");
        }
    }
    Ok(match answer {
        Some(answer) if answer.action == "allow" => AskAnswer::Allowed { card: id, rang },
        Some(_) => AskAnswer::Denied,
        None => AskAnswer::None { rang },
    })
}

/// Gives a send a few seconds to be delivered; if it is still waiting (their
/// phone is asleep), rings their doorbell (`peer.doorbell`) so the phone wakes
/// and comes online for it. Returns whether it rang. Never fails the command:
/// without a doorbell the message still goes once they're online.
fn ring_if_waiting(
    socket: &str,
    identity: Option<&str>,
    target: &idfon_protocol::Peer,
    operation_id: &str,
    json: bool,
) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        let status = call_plain(
            socket,
            &rpc::OperationGet {
                operation_id: operation_id.to_owned(),
                timeout_ms: None,
            },
            identity,
        )
        .ok()
        .and_then(|response| ux::ok_result(response).ok())
        .and_then(|result| result["operation"]["status"].as_str().map(str::to_owned));
        if status.as_deref() == Some("delivered") {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let response = call_plain(
        socket,
        &rpc::PeerDoorbell {
            peer: target.id.clone(),
        },
        identity,
    );
    let note = match response {
        Ok(response) => match ux::ok_result(response) {
            Ok(result) if result["skipped"].is_string() => {
                Some(format!("{}'s phone was rung a moment ago", target.name))
            }
            Ok(result) if result["rung"].as_u64().unwrap_or(0) > 0 => {
                if !json {
                    eprintln!("{} isn't online; rang their phone", target.name);
                }
                return true;
            }
            Ok(_) => Some(format!(
                "{} isn't online, and their phone has no push registered",
                target.name
            )),
            Err(error) => Some(format!(
                "{} isn't online, and their phone couldn't be rung: {error}",
                target.name
            )),
        },
        Err(error) => Some(format!(
            "{} isn't online, and their phone couldn't be rung: {error}",
            target.name
        )),
    };
    if let (Some(note), false) = (note, json) {
        eprintln!("{note}");
    }
    false
}

/// Text and signaled-blob modes of `send` (PEER required).
fn send_payload(
    socket: &str,
    stdin_json: bool,
    args: &SendArgs,
    peer: &str,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    if let Some(file) = &args.file {
        let file = if file == "-" { None } else { Some(file) };
        return cmd_send_data(socket, args, peer, file, json, identity);
    }
    let Some(text) = args.message.clone().or_else(|| args.text.clone()) else {
        return Err(io::Error::other(
            "nothing to send: give a MESSAGE (`idfon send bob \"hi\"`) or --file FILE",
        ));
    };
    // Per-invocation key by default: unique across the daemon's persisted
    // operations, so retries (handled within one operation) stay
    // exactly-once. Pass --idempotency-key only for deliberate
    // cross-invocation dedup of the same message.
    let key = args.idempotency_key.clone().unwrap_or_else(|| unique("idfon-text"));
    // Resolve and take the reply baseline before sending: a fast reply
    // must not land before the cursor we wait from.
    let reply_from = if args.wait {
        Some((
            ux::resolve_peer(socket, identity, peer)?,
            ux::latest_cursor(socket, identity),
        ))
    } else {
        None
    };
    let response = call(socket, &message_for(args, peer, text, key), identity, stdin_json)?;
    let Some((target, baseline)) = reply_from else {
        if json || !response.ok {
            return finish(response, json);
        }
        // The daemon delivers it from here; whether it arrived is not known
        // yet, and an offline contact's may never.
        let operation_id = result_str(&response, "operation_id");
        println!("queued for {peer} ({operation_id}); {}", delivery_check(&operation_id));
        return Ok(());
    };
    if !response.ok {
        return Err(request_error(&response));
    }
    let operation_id = result_str(&response, "operation_id");
    let peers = ux::all_peers(socket, identity);
    let reply = wait_reply(socket, identity, peer, &operation_id, baseline, args.timeout, |event| {
        let data = &event["data"];
        ux::peer_matches(&peers, &target, data["peer_id"].as_str().unwrap_or(""))
            && data["conversation"].is_null()
            && !data["text"].as_str().unwrap_or("").starts_with("IDFON-")
    })?;
    match reply {
        Some(event) if json => print_result(json!({
            "operation_id": operation_id,
            "from": target.name,
            "text": event["data"]["text"],
            "reply": event,
        }))?,
        Some(event) => println!(
            "{}: {}",
            target.name,
            ux::reply_text(event["data"]["text"].as_str().unwrap_or_default())
        ),
        None => {
            return Err(timed_out(format!(
                "delivered, but no reply from {peer} within {}; a later reply shows in \
                 `idfon inbox --from {peer} --new`",
                ux::human_duration(args.timeout)
            )))
        }
    }
    Ok(())
}

/// One message to `peer` with `send`'s flags, which a text, a file and the
/// file's caption share.
fn message_for(args: &SendArgs, peer: &str, text: String, idempotency_key: String) -> rpc::MessageSend {
    rpc::MessageSend {
        peer: peer.to_owned(),
        text: Some(text),
        idempotency_key,
        conversation: args.conversation.clone(),
        context: args.context.clone(),
        capability_ticket: args.capability_ticket.clone(),
        retries: args.retries,
        delivery: Some(delivery_policy(
            &args.delivery,
            args.endpoint_ids.clone(),
            args.device_class.clone(),
        )),
        durable: false,
    }
}

/// `idfon send PEER --file FILE ["caption"]`: stores stdin/FILE as a blob,
/// signals the ticket to the peer through the message path (IDFON-FILE/1
/// envelope) and waits until the peer acknowledges delivery; then the same
/// for the caption, a message of its own.
fn cmd_send_data(
    socket: &str,
    args: &SendArgs,
    peer: &str,
    file: Option<&String>,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    let response = put_data(socket, file, None, None, identity)?;
    let ticket = result_str(&response, "blob_ticket");
    let size = result_usize(&response, "size_bytes");
    let name = file.and_then(|file| Path::new(file).file_name()?.to_str());
    let text = ux::file_envelope(&ticket, name, size);
    // Its own key per run, like a text: the same file can be sent again, and
    // a send that failed can be repeated. Short (a receiver takes 512 bytes)
    // and without a `:` (apps name a message by its key up to the first one).
    let key = args.idempotency_key.clone().unwrap_or_else(|| unique("idfon-file"));
    let caption = args.message.as_ref().or(args.text.as_ref());
    let caption = caption
        .filter(|caption| !caption.is_empty())
        .map(|caption| message_for(args, peer, caption.clone(), format!("caption-{key}")));
    let operation_id = deliver(socket, identity, &message_for(args, peer, text, key))?;
    let caption_id = caption
        .map(|caption| deliver(socket, identity, &caption))
        .transpose()
        .map_err(|error| prefixed("the file was delivered, but not its message: ", error))?;
    if json {
        let mut result = json!({
            "blob_ticket": ticket,
            "operation_id": operation_id,
            "size_bytes": size,
            "status": "delivered",
        });
        if let Some(id) = caption_id {
            result["message_operation_id"] = json!(id);
        }
        return print_result(result);
    }
    println!(
        "sent {} to {peer} ({size} bytes, delivered){}",
        file.map_or("stdin", String::as_str),
        if caption_id.is_some() {
            ", then your message"
        } else {
            ""
        }
    );
    Ok(())
}

/// Sends a message and waits until the peer has it; returns its operation id.
/// The daemon ends a send that can't arrive within its deadline.
fn deliver(socket: &str, identity: Option<&str>, message: &rpc::MessageSend) -> io::Result<String> {
    let response = call_plain(socket, message, identity)?;
    if !response.ok {
        return Err(request_error(&response));
    }
    let operation_id = result_str(&response, "operation_id");
    loop {
        let params = rpc::OperationWait {
            operation_id: operation_id.clone(),
            timeout_ms: None,
        };
        let operation = ux::ok_result(call_plain(socket, &params, identity)?)?["operation"].take();
        match operation["status"].as_str().unwrap_or_default() {
            "delivered" => return Ok(operation_id),
            "failed" | "expired" | "cancelled" => {
                return Err(undelivered(&format!("not delivered to {}", message.peer), operation))
            }
            _ => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// `idfon recv`: saves a file a peer sent (an `IDFON-FILE/1` message). Takes
/// the oldest one that arrived within `since` and no `recv` saved before,
/// else waits for the next.
fn cmd_recv(
    socket: &str,
    out: Option<&String>,
    from: Option<&str>,
    since: Duration,
    timeout: Duration,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    let from = from
        .map(|reference| ux::resolve_peer(socket, identity, reference))
        .transpose()?;
    let peers = ux::all_peers(socket, identity);
    let is_file = |event: &Value| {
        let data = &event["data"];
        from.as_ref()
            .is_none_or(|peer| ux::peer_matches(&peers, peer, data["peer_id"].as_str().unwrap_or("")))
            && ux::data_envelope(data["text"].as_str().unwrap_or("")).is_some()
    };
    let cutoff = ux::unix_now().saturating_sub(since.as_secs());
    let timestamp = |event: &Value| match &event["timestamp"] {
        Value::String(text) => text.parse().unwrap_or(0),
        other => other.as_u64().unwrap_or(0),
    };
    let taken = ux::Taken::load(socket, identity);
    let mut events = ux::message_events(socket, identity, None)?;
    // Wait from the end of this list, not from a later look at the newest
    // cursor: a file arriving in between was passed over.
    let after = match events.last().and_then(|event| event["cursor"].as_str()) {
        Some(cursor) => Some(cursor.to_owned()),
        None => ux::latest_cursor(socket, identity),
    };
    events.retain(|event| is_file(event) && timestamp(event) >= cutoff && !taken.has(event));
    if events.is_empty() {
        eprintln!("waiting up to {} for a file...", ux::human_duration(timeout));
        let event = ux::wait_message(socket, identity, after, timeout, is_file)?.ok_or_else(|| {
            timed_out(format!(
                "no new file arrived within {}{}; once it is sent, run recv again (it takes a \
                 file that arrived in the last {}, each once: `idfon inbox --json` has the \
                 tickets, and `idfon get TICKET` saves one again)",
                ux::human_duration(timeout),
                from.as_ref()
                    .map(|peer| format!(" from {}", peer.name))
                    .unwrap_or_default(),
                ux::human_duration(since)
            ))
        })?;
        events.push(event);
    }
    // With --json, stdout carries the envelope: no --out saves to a temp file.
    let spill = match out {
        None if json => Some(out_path(None, "recv", "bin")?),
        _ => None,
    };
    let out = out.or(spill.as_ref());
    // One file that can't be fetched (its sender went offline) must not hold
    // back the ones after it.
    let mut failed = None;
    for event in events {
        let data = &event["data"];
        let (ticket, declared_size) =
            ux::data_envelope(data["text"].as_str().unwrap_or("")).expect("filtered to files");
        let peers = ux::all_peers(socket, identity);
        let sender = ux::sender_name(&peers, data["peer_id"].as_str().unwrap_or(""));
        let mut written = 0;
        if let Err(error) = fetch_to(socket, &ticket, out, identity, &mut written) {
            let answer = error.get_ref().and_then(|inner| inner.downcast_ref::<Failure>());
            let Some(Failure(response, _)) = answer.filter(|_| written == 0) else {
                return Err(error);
            };
            // One that never will be (a broken ticket) is not tried again.
            if matches!(&response.body, ResponseBody::Failure { error, .. } if !error.retryable) {
                ux::Taken::load(socket, identity).add(&event);
            }
            eprintln!("could not fetch a file from {}: {error}", ux::peer_text(&sender));
            failed.get_or_insert(error);
            continue;
        }
        // Its bytes are what the ticket names: they won't be others next time.
        ux::Taken::load(socket, identity).add(&event);
        if let Some(size) = declared_size {
            if written != size {
                return Err(io::Error::other(format!(
                    "received {written} bytes but the sender declared {size}"
                )));
            }
        }
        if json {
            return print_result(json!({"from": sender, "ticket": ticket, "out": out, "bytes": written}));
        }
        eprintln!(
            "saved {written} bytes from {sender}{}",
            out.map(|path| format!(" to {path}")).unwrap_or_default()
        );
        return Ok(());
    }
    Err(failed.expect("no file was saved, so one failed"))
}

/// Copies stdin to a temp file the daemon can open; returns its path.
fn spool_stdin() -> io::Result<std::path::PathBuf> {
    let path = env::temp_dir().join(format!("{}.wav", unique("idfon-stream")));
    let data = read_stdin()?;
    std::fs::write(&path, data).map_err(|error| cannot("write", &path.display().to_string(), error))?;
    Ok(path)
}

/// All of stdin. Empty is an error: a command with no FILE reads stdin, and
/// under `idfon mcp server` (or `< /dev/null`) it is empty, which would send
/// or store nothing.
fn read_stdin() -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    std::io::Read::read_to_end(&mut std::io::stdin(), &mut data)?;
    if data.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "no data on stdin; pass FILE",
        ));
    }
    Ok(data)
}

/// Resolves --file to a daemon-readable path; stdin (None or "-") is spooled
/// to a temp file because the daemon opens the path itself.
fn resolve_stream_file(file: Option<&String>) -> io::Result<String> {
    match file {
        None => {
            let path = spool_stdin()?;
            path.to_str()
                .map(str::to_string)
                .ok_or_else(|| io::Error::other("temp path not utf-8"))
        }
        Some(path) if path == "-" => {
            let path = spool_stdin()?;
            path.to_str()
                .map(str::to_string)
                .ok_or_else(|| io::Error::other("temp path not utf-8"))
        }
        Some(path) => ux::daemon_path(path),
    }
}

/// `idfon listen TICKET`: records a remote live broadcast for --seconds
/// (default 15) into --out (default: a temp file copied to stdout). With
/// --video, records the selected rendition's encoded H.264 (Annex B).
#[allow(clippy::too_many_arguments)]
fn cmd_listen(
    socket: &str,
    ticket: &str,
    out: Option<&String>,
    seconds: Option<u64>,
    video: bool,
    quality: Option<&str>,
    relay: bool,
    json: bool,
    identity: Option<&str>,
) -> io::Result<()> {
    let ext = if video { "h264" } else { "wav" };
    let params = rpc::LiveSubscribe {
        ticket: ticket.to_owned(),
        out: out_path(out, "listen", ext)?,
        video,
        relay,
        quality: quality.map(str::to_owned),
        seconds,
    };
    let response = call_plain(socket, &params, identity)?;
    if !response.ok {
        return Err(request_error(&response));
    }
    let written_path = match &response.body {
        ResponseBody::Success { result, .. } => result
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => return Err(io::Error::other("unexpected response")),
    };
    // With --json, stdout carries the envelope; its `out` names the temp file.
    if json {
        return print_envelope(&response);
    }
    if out.is_none() {
        copy_out(&written_path)?;
    }
    if video {
        eprintln!(
            "listen: wrote {} ({} frames, {} ms)",
            written_path,
            result_str(&response, "frames"),
            result_str(&response, "duration_ms"),
        );
    } else {
        eprintln!(
            "listen: wrote {} ({})",
            written_path,
            result_str(&response, "duration_ms") + " ms audio"
        );
    }
    Ok(())
}

/// Prints a temp file the daemon wrote, and removes it.
fn copy_out(path: &str) -> io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    // Gone from the folder first: a reader that stops early ends the program.
    let _ = std::fs::remove_file(path);
    io::copy(&mut file, &mut io::stdout().lock()).map_err(stdout_error)?;
    Ok(())
}

/// `idfon answer`: waits for an inbound 1:1 call and records it to --out
/// (default: a temp file copied to stdout). With --video, records the
/// selected rendition's encoded H.264 (Annex B).
fn cmd_answer(socket: &str, args: &AnswerArgs, json: bool, identity: Option<&str>) -> io::Result<()> {
    let out = args.out.as_ref();
    let ext = if args.video { "h264" } else { "wav" };
    let params = rpc::LiveAnswer {
        peer: args.from.clone(),
        out: out_path(out, "answer", ext)?,
        video: args.video,
        relay: !args.no_relay,
        quality: args.quality.clone(),
        seconds: Some(ux::ceil_secs(args.duration)),
        wait: Some(ux::ceil_secs(args.timeout)),
    };
    let response = call_plain(socket, &params, identity)?;
    if !response.ok {
        return Err(request_error(&response));
    }
    let written_path = match &response.body {
        ResponseBody::Success { result, .. } => result
            .get("out")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        _ => return Err(io::Error::other("unexpected response")),
    };
    // With --json, stdout carries the envelope; its `out` names the temp file.
    if json {
        return print_envelope(&response);
    }
    if out.is_none() {
        copy_out(&written_path)?;
    }
    eprintln!(
        "answer: wrote {} ({})",
        written_path,
        result_str(&response, "duration_ms") + " ms audio"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two sends in the same microsecond got one key, and the daemon refused
    /// the second message.
    #[test]
    fn commands_at_the_same_instant_get_different_names() {
        let now = Duration::from_micros(1);
        assert_ne!(unique_at("idfon-text", now, 7), unique_at("idfon-text", now, 8));
    }

    /// People and AI tools read what an argument is for in the help.
    #[test]
    fn every_argument_says_what_it_is_for() {
        fn silent(command: &clap::Command, path: &str, found: &mut Vec<String>) {
            for arg in command.get_arguments().filter(|arg| !arg.is_hide_set()) {
                if arg.get_help().is_none() {
                    found.push(format!("{path} {}", arg.get_id()));
                }
            }
            for sub in command.get_subcommands().filter(|sub| !sub.is_hide_set()) {
                silent(sub, &format!("{path} {}", sub.get_name()), found);
            }
        }
        let mut found = Vec::new();
        silent(&<Cli as clap::CommandFactory>::command(), "idfon", &mut found);
        assert!(found.is_empty(), "no help for: {found:#?}");
    }

    /// `ps` shows a command's arguments to every local user.
    #[test]
    fn no_argument_takes_a_secret() {
        fn secrets(command: &clap::Command, found: &mut Vec<String>) {
            found.extend(
                command
                    .get_arguments()
                    .filter_map(|arg| arg.get_long())
                    .filter(|name| {
                        ["token", "secret", "password", "key"]
                            .iter()
                            .any(|word| name.split('-').next_back() == Some(word))
                    })
                    .map(|name| format!("{} --{name}", command.get_name())),
            );
            command.get_subcommands().for_each(|sub| secrets(sub, found));
        }
        let mut found = Vec::new();
        secrets(&<Cli as clap::CommandFactory>::command(), &mut found);
        found.retain(|name| !name.ends_with("--idempotency-key"));
        assert!(found.is_empty(), "secrets on the command line: {found:#?}");
    }

    #[test]
    fn cli_failures_share_the_daemon_envelope() {
        let envelope = serde_json::to_value(failure_envelope("send", ErrorCode::Timeout, "no reply".into())).unwrap();
        assert_eq!(envelope["ok"], false);
        assert_eq!(envelope["id"], "cli");
        assert_eq!(envelope["operation"], "send");
        assert_eq!(envelope["error"]["code"], "timeout");
        assert_eq!(envelope["error"]["message"], "no reply");
        assert!(envelope.get("result").is_none());
        let daemon = failure_envelope("message.send", ErrorCode::InvalidRequest, "peer not found".into());
        let error = request_error(&daemon);
        assert_eq!(error.to_string(), "InvalidRequest: peer not found");
        assert!(error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Failure>())
            .is_some());
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("idfon").chain(args.iter().copied()))
    }

    /// `idfon wait --type` looks on from where each round ended, as the
    /// waits for a message do.
    #[test]
    fn a_wait_for_one_type_goes_on_from_where_it_looked() {
        let (socket, served) = ux::tests::waits_answered(
            "wait-type",
            vec![
                json!({"events": [], "cursor": "cur_5"}),
                json!({"events": [{"cursor": "cur_9"}], "cursor": "cur_9"}),
            ],
        );
        let Ok(Command::Wait(args)) = parse(&["wait", "--after", "cur_1", "--type", "x"]).map(|cli| cli.command) else {
            panic!("not wait");
        };
        cmd_wait(&socket, args, true, None, false).unwrap();
        let looked_from = served.join().unwrap();
        assert_eq!(looked_from, [Some("cur_1".to_owned()), Some("cur_5".to_owned())]);
    }

    /// `-` is stdout for every command that writes a file.
    #[test]
    fn a_dash_is_stdout() {
        for args in [
            &["get", "blobx", "-o", "-"][..],
            &["recv", "-o", "-"],
            &["fetch", "idfon://a/b", "--out", "-"],
            &["answer", "-o", "-"],
            &["live", "watch", "ilv1:x", "-o", "-"],
            &["contact", "export", "--out", "-"],
        ] {
            let mut command = parse(args).unwrap().command;
            dash_is_stdout(&mut command);
            let out = match command {
                Command::Get(args) => args.out,
                Command::Recv(args) => args.out,
                Command::Fetch(args) => args.out,
                Command::Answer(args) => args.out,
                Command::Live(LiveCmd::Watch { out, .. }) | Command::Contact(ContactCmd::Export { out, .. }) => out,
                _ => panic!("{args:?} writes no file"),
            };
            assert_eq!(out, None, "{args:?}");
        }
    }

    #[test]
    fn a_peer_id_is_told_from_a_mistyped_path() {
        assert!(is_peer_id(&"aB3".repeat(22)[..64]));
        assert!(is_peer_id(&"k5".repeat(26)));
        for text in [
            "",
            "carol.vfc",
            "https://example.com/c/x",
            &"g".repeat(64),
            &"a".repeat(63),
        ] {
            assert!(!is_peer_id(text), "{text}");
        }
    }

    /// A caption goes with the file; what a file send can't do is refused
    /// instead of dropped.
    #[test]
    fn send_file_takes_a_caption_and_refuses_a_wait() {
        let send = |args: &[&str]| match parse(args).map(|cli| cli.command) {
            Ok(Command::Send(args)) => args,
            Ok(_) => panic!("{args:?} is not send"),
            Err(error) => panic!("{args:?}: {error}"),
        };
        for args in [
            ["send", "bob", "the plan", "--file", "a.pdf"],
            ["send", "bob", "--file", "a.pdf", "the plan"],
        ] {
            let sent = send(&args);
            assert_eq!(sent.message.as_deref(), Some("the plan"));
            assert_eq!(sent.file.as_deref(), Some("a.pdf"));
        }
        assert_eq!(send(&["send", "bob", "--file"]).file.as_deref(), Some("-"), "stdin");
        for flag in [&["--wait"][..], &["--timeout", "5s"], &["--context", "x"]] {
            let args = [&["send", "bob", "--file", "a.pdf"], flag].concat();
            assert!(parse(&args).is_err(), "{args:?}");
        }
        send(&["send", "bob", "hi", "--wait", "--timeout", "5s"]);
        send(&["send", "bob", "--stream", "--file", "a.wav"]);
        // What the flags ask for reaches the file's message and the caption's.
        let args = send(&[
            "send",
            "bob",
            "hi",
            "--file",
            "a.pdf",
            "--retries",
            "2",
            "--delivery",
            "one",
        ]);
        let message = message_for(&args, "bob", "hi".into(), "k".into());
        assert_eq!(message.retries, Some(2));
        assert_eq!(serde_json::to_value(message.delivery).unwrap()["mode"], "one");
    }

    /// The daemon cuts a recording or a wait for a call at 10 minutes; asking
    /// for more is an error, and the help says so.
    #[test]
    fn recordings_over_the_limit_are_refused() {
        for args in [
            &["answer", "--duration"][..],
            &["answer", "--timeout"],
            &["live", "watch", "ilv1:x", "--duration"],
        ] {
            assert!(parse(&[args, &["10m"]].concat()).is_ok(), "{args:?}");
            let error = parse(&[args, &["11m"]].concat()).err().expect("over the limit");
            assert!(error.to_string().contains("10m at most"), "{error}");
        }
        assert!(parse(&["get", "ilv1:x", "--seconds", "600"]).is_ok());
        assert!(parse(&["get", "ilv1:x", "--seconds", "601"]).is_err());
        let Ok(Command::Answer(answer)) = parse(&["answer"]).map(|cli| cli.command) else {
            panic!("not answer");
        };
        assert_eq!((answer.timeout.as_secs(), answer.duration.as_secs()), (120, 60));
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("answer")
            .map(|answer| answer.render_help().to_string())
            .unwrap();
        for text in ["10m at most", "[default: 2m]", "[default: 60s]"] {
            assert!(help.contains(text), "{text}: {help}");
        }
    }

    /// The daemon writes the file and runs in another folder.
    #[test]
    fn out_is_handed_over_as_an_absolute_path() {
        let here = env::current_dir().unwrap();
        assert_eq!(
            Path::new(&out_path(Some(&"rec/a.wav".into()), "answer", "wav").unwrap()),
            here.join("rec/a.wav")
        );
        assert_eq!(
            out_path(Some(&"/tmp/a.wav".into()), "answer", "wav").unwrap(),
            "/tmp/a.wav"
        );
        assert!(Path::new(&out_path(None, "answer", "wav").unwrap()).is_absolute());
    }

    #[test]
    fn a_misspelt_capability_is_refused_with_the_known_ones() {
        for known in [
            "message.receive",
            "live.video.publish",
            "mcp.transport",
            "agent.receive",
        ] {
            known_capability(known).unwrap();
        }
        let refused = known_capability("message.recieve").unwrap_err();
        assert!(
            refused.contains("message.receive") && refused.contains("--custom"),
            "{refused}"
        );
    }

    fn failure(error: &io::Error) -> (ErrorCode, String, bool, Option<Value>) {
        let Some(Failure(response, result)) = error.get_ref().and_then(|inner| inner.downcast_ref()) else {
            panic!("{error} has no envelope");
        };
        let ResponseBody::Failure { error, .. } = &response.body else {
            panic!("not a failure");
        };
        (
            error.code.clone(),
            error.message.clone(),
            error.retryable,
            result.clone(),
        )
    }

    #[test]
    fn a_send_that_did_not_arrive_says_why_and_keeps_the_operation() {
        let ended = |status: &str, reason: Value| {
            let operation = json!({"id": "op_1", "status": status, "failure": reason});
            failure(&undelivered("not delivered to bob", operation))
        };
        let (code, message, retryable, result) = ended("failed", json!("unreachable"));
        assert_eq!((code, retryable), (ErrorCode::PeerOffline, true));
        assert!(message.starts_with("not delivered to bob: "), "{message}");
        assert_eq!(result.unwrap()["operation"]["id"], "op_1");
        let (code, message, retryable, _) = ended("failed", json!("refused"));
        assert_eq!((code, retryable), (ErrorCode::Unauthorized, false), "{message}");
        assert_eq!(ended("cancelled", Value::Null).0, ErrorCode::Cancelled);
        assert_eq!(ended("expired", json!("too_old")).0, ErrorCode::PeerOffline);
        // The prefix keeps the code and the operation.
        let error = undelivered("not delivered to bob", json!({"id": "op_2", "status": "failed"}));
        let (code, message, _, result) = failure(&prefixed("the file was delivered, but ", error));
        assert_eq!(code, ErrorCode::PeerOffline);
        assert!(
            message.starts_with("the file was delivered, but not delivered"),
            "{message}"
        );
        assert_eq!(result.unwrap()["operation"]["id"], "op_2");
    }

    #[test]
    fn a_room_add_says_who_was_added_and_who_was_there() {
        let line = |added: Value| {
            let members = ["sam", "kim"].map(str::to_owned);
            room_added("team", &members, &["s1", "k1"].map(str::to_owned), &added)
        };
        assert_eq!(line(json!(["s1", "k1"])), "added sam, kim to team");
        assert_eq!(line(json!(["k1"])), "added kim to team; already in it: sam");
        assert_eq!(line(json!([])), "already in team: sam, kim");
    }

    #[test]
    fn a_room_send_says_who_it_is_queued_for() {
        let peer = |name: &str, id: &str| -> idfon_protocol::Peer {
            serde_json::from_value(json!({
                "id": id, "identity": "default", "name": name, "endpoint_id": id, "aliases": [], "created_at": "0", "updated_at": "0"
            }))
            .unwrap()
        };
        let peers = [peer("bob", "bb"), peer("carol", "cc")];
        let refused = json!([{"peer": "cc", "code": "capability_denied", "message": "no grant"}]);
        assert_eq!(
            room_sent(
                "team",
                &json!({"operation_ids": ["op_1", "op_2"], "failures": []}),
                &peers
            )
            .unwrap(),
            "queued for 2 members of team (op_1, op_2)"
        );
        assert_eq!(
            room_sent("team", &json!({"operation_ids": ["op_1"], "failures": refused}), &peers).unwrap(),
            "queued for 1 member of team (op_1); not for carol (no grant)"
        );
        let nobody = room_sent("team", &json!({"operation_ids": [], "failures": refused}), &peers).unwrap_err();
        let (code, message, _, result) = failure(&nobody);
        assert_eq!(code, ErrorCode::CapabilityDenied);
        assert_eq!(message, "not sent to team: carol (no grant)");
        assert_eq!(result.unwrap()["failures"], refused);
        let empty = room_sent("team", &json!({"operation_ids": [], "failures": []}), &peers).unwrap_err();
        assert!(empty.to_string().contains("no other members"), "{empty}");
    }

    /// `contact invite`, with the global `--identity` on either side; the
    /// public link it replaced is gone.
    #[test]
    fn contact_invite_parses() {
        let invite = |args: &[&str]| match parse(args).map(|cli| (cli.identity, cli.command)) {
            Ok((identity, Command::Contact(ContactCmd::Invite))) => identity,
            Ok(_) => panic!("{args:?} is not contact invite"),
            Err(error) => panic!("{args:?}: {error}"),
        };
        assert_eq!(invite(&["contact", "invite"]), None);
        assert_eq!(
            invite(&["--identity", "work", "contact", "invite"]),
            Some("work".into())
        );
        assert_eq!(
            invite(&["contact", "invite", "--identity", "work"]),
            Some("work".into())
        );
        assert!(parse(&["contact", "link"]).is_err(), "Public Link is parked");
    }

    /// The greeting after an add that kept a swap token: the apps' words,
    /// your name as `IDFON-FROM/1`, and an outbox item.
    #[test]
    fn the_greeting_says_who_you_are_and_waits_for_them() {
        let named = greeting("peer-1", " Maya ");
        assert_eq!(named.peer, "peer-1");
        assert_eq!(
            named.text.as_deref(),
            Some("Hi, it's Maya. I just added you.\nIDFON-FROM/1\nname=TWF5YQ==")
        );
        assert!(named.durable);
        assert_eq!(greeting("peer-1", "").text.as_deref(), Some("Hi! I just added you."));
    }

    #[test]
    fn short_links_are_told_from_add_links_and_refs() {
        for short in [
            "https://idfon.net/c/k3x9q2mpz7",
            " https://IDFON.net/c/K3X9Q2MPZ7/ ",
            "https://idfon.net/c/k3x9q2mpz7?s=20",
            "http://127.0.0.1:8080/c/k3x9q2mpz7",
        ] {
            assert!(is_short_link(short), "{short}");
            assert!(!is_add_link(short), "{short}");
        }
        for other in [
            "https://idfon.net/go/add/eyJ2IjoxfQ",
            "idfon://add/eyJ2IjoxfQ",
            "https://idfon.net/c/",
            "https://idfon.net/k3x9q2mpz7",
            "https:///c/k3x9q2mpz7",
            "ftp://idfon.net/c/k3x9q2mpz7",
            "k3x9q2mpz7",
            "carol.vcf",
            "",
        ] {
            assert!(!is_short_link(other), "{other}");
        }
        assert!(is_add_link("idfon://add/eyJ2IjoxfQ"));
        assert!(is_add_link("https://idfon.net/go/add/eyJ2IjoxfQ"));
        assert!(!is_add_link("https://example.com/go/add/eyJ2IjoxfQ"));
    }

    /// `peer add` takes a short link (it says so in its help).
    #[test]
    fn peer_add_takes_a_short_link() {
        match parse(&["peer", "add", "https://idfon.net/c/k3x9q2mpz7"]).map(|cli| cli.command) {
            Ok(Command::Peer(PeerCmd::Add { peer_ref, .. })) => {
                assert_eq!(peer_ref.as_deref(), Some("https://idfon.net/c/k3x9q2mpz7"))
            }
            _ => panic!("not peer add"),
        }
        let mut command = Cli::command();
        let help = command
            .find_subcommand_mut("peer")
            .and_then(|peer| peer.find_subcommand_mut("add"))
            .map(|add| add.render_help().to_string())
            .unwrap();
        assert!(help.contains("https://idfon.net/c/"), "{help}");
    }

    /// A tool's approval counts only the approver's own key, not whatever
    /// else its contact record lists.
    #[test]
    fn an_exact_answer_is_the_contacts_own() {
        let peer: idfon_protocol::Peer = serde_json::from_value(json!({
            "id": "aa", "identity": "default", "name": "phone", "endpoint_id": "bb", "aliases": [], "created_at": "0", "updated_at": "0"
        }))
        .unwrap();
        assert!(Answerer::Peer(&peer, &[]).is("aa") && Answerer::Peer(&peer, &[]).is("bb"));
        assert!(Answerer::Id(&peer.id).is("aa"));
        assert!(!Answerer::Id(&peer.id).is("bb"));
        assert!(Answerer::Anyone.is("cc") && !Answerer::Peer(&peer, &[]).is("cc"));
    }

    #[test]
    fn splits_idfon_resource_urls() {
        assert_eq!(
            split_idfon_url("idfon://acct/fs/a.txt").unwrap(),
            ("acct".to_string(), "/fs/a.txt".to_string())
        );
        assert_eq!(
            split_idfon_url("idfon://acct").unwrap(),
            ("acct".to_string(), "/".to_string())
        );
        assert!(split_idfon_url("https://x/y").is_err());
        assert!(split_idfon_url("idfon:///x").is_err());
    }

    #[test]
    fn http_get_parses_status_and_body() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
                .unwrap();
        });
        // Refused before it connects.
        for path in ["/x HTTP/1.1\r\nX: y", "/a b", "/a\nb"] {
            assert_eq!(
                http_get(&addr, path, "tok").unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let (status, body) = http_get(&addr, "/x", "tok").unwrap();
        assert_eq!(status, 200);
        assert_eq!(body, b"hello");
        server.join().unwrap();
    }
}
