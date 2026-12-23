//! What an `idfon mcp server` tool call may do with this computer's files.
//!
//! Text from other people reaches the model through the tools, so a path in a
//! call may be an attacker's choice: sending `~/.ssh/id_ed25519` leaks a key,
//! saving over a shell startup file runs code. So a call gets one folder
//! (`mcp.files_dir`, default `~/idfon-files`):
//!
//! - a file **shared** from the folder goes; any other file needs an Allow
//!   from the user's phone ([`Files::approve`]);
//! - a **save** lands in the folder, on a new name, or is refused;
//! - a **publish** (a public URL) always needs the Allow.
//!
//! The user picks the folder and the approving contact in a terminal
//! (`config set` is not a tool). Commands typed in a terminal are not limited.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use serde_json::{Map, Value};

use crate::ux;

/// What a call does with the file an argument names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rule {
    /// Goes to a contact, or to whoever holds the ticket the command prints.
    Share,
    /// Goes to a public URL.
    Publish,
    /// Is written.
    Save,
    /// Is read on this computer only; nothing of it leaves or is printed. The
    /// argument may be something else than a file (`peer add` takes a link).
    Read,
}

/// Every tool argument that names a local file. An argument missing here
/// fails `every_file_argument_has_a_rule`.
pub const FILE_ARGS: &[(&str, &str, Rule)] = &[
    ("send", "file", Rule::Share),
    ("put", "file", Rule::Share),
    ("call", "file", Rule::Share),
    ("live_publish", "file", Rule::Share),
    ("publish", "file", Rule::Publish),
    ("recv", "out", Rule::Save),
    ("get", "out", Rule::Save),
    ("live_watch", "out", Rule::Save),
    ("answer", "out", Rule::Save),
    ("contact_export", "out", Rule::Save),
    ("fetch", "out", Rule::Save),
    // Adds the contacts in a vCard: a file without one is an error that
    // doesn't quote it.
    ("contact_import", "file", Rule::Read),
    ("peer_add", "input", Rule::Read),
];

/// No answer in this long is a no.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

/// A question for the user's phone.
#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub title: String,
    pub detail: String,
}

/// How [`Files`] reaches people; a stand-in in the tests.
pub trait People: Send + Sync {
    /// The contact a reference names: (id, name).
    fn contact(&self, reference: &str) -> io::Result<(String, String)>;
    /// Asks the contact with this id. Ok only for an Allow signed by it.
    fn ask(&self, approver: &str, question: &Question, timeout: Duration) -> io::Result<()>;
}

/// The daemon's contacts, and `idfon ask`.
pub struct Daemon {
    pub socket: String,
    pub identity: Option<String>,
}

impl People for Daemon {
    fn contact(&self, reference: &str) -> io::Result<(String, String)> {
        let peer = ux::resolve_peer(&self.socket, self.identity.as_deref(), reference)?;
        Ok((peer.id, peer.name))
    }

    fn ask(&self, approver: &str, question: &Question, timeout: Duration) -> io::Result<()> {
        let identity = self.identity.as_deref();
        let target = ux::resolve_peer(&self.socket, identity, approver)?;
        // A reference also matches names: only the contact with this very id.
        if target.id != approver {
            return Err(io::Error::other(
                "the approving contact (`ask.peer`) is not in your contacts",
            ));
        }
        crate::ask_for_tool(
            &self.socket,
            identity,
            &target,
            &question.title,
            &question.detail,
            timeout,
        )
    }
}

/// The limits for one server run. Read once at start, so nothing a call does
/// moves the folder or picks another approver.
pub struct Files<P> {
    dir: PathBuf,
    home: Option<PathBuf>,
    /// `ask.peer` as set; only an id is used (see [`is_id`]).
    approver: Option<String>,
    people: P,
    /// One question at a time on the phone.
    // carried-state: scope=request, ends=the guard drops when approve returns
    asking: Mutex<()>,
}

impl<P: People> Files<P> {
    pub fn from_settings(people: P) -> Self {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
        let dir = idfon_config::get("IDFON_MCP_FILES_DIR")
            .map(|dir| expand(&dir, home.as_deref()))
            .unwrap_or_else(|| home.clone().unwrap_or_default().join("idfon-files"));
        Self::new(dir, home, idfon_config::get("IDFON_ASK_PEER"), people)
    }

    fn new(dir: PathBuf, home: Option<PathBuf>, approver: Option<String>, people: P) -> Self {
        Self {
            dir,
            home,
            approver,
            people,
            asking: Mutex::new(()),
        }
    }

    /// For the server's instructions.
    pub fn describe(&self) -> String {
        format!(
            "Files: tools work in {dir}; a relative path is inside it. Sending or sharing a file from \
             anywhere else, and every `publish`, waits up to {wait} for the user's Allow on their phone. \
             Files are saved only inside {dir}, and never over an existing file. Don't work around a \
             refusal; tell the user.",
            dir = self.dir.display(),
            wait = ux::human_duration(APPROVAL_TIMEOUT),
        )
    }

    /// Applies the rules to a call. On Ok, `arguments` holds the checked
    /// absolute path (and, after an approval, the approved contact's id), and
    /// the returned value cleans up a save that never happened.
    pub fn check(&self, tool: &str, arguments: &mut Map<String, Value>) -> Result<Saves, String> {
        let mut saves = Saves::default();
        for (_, name, rule) in FILE_ARGS.iter().filter(|(of, ..)| *of == tool) {
            let raw = match arguments.get(*name) {
                None | Some(Value::Null) => continue,
                Some(Value::String(raw)) => raw.clone(),
                Some(_) => return Err(format!("{name} must be a path")),
            };
            let path = match rule {
                Rule::Read => match self.card(&raw) {
                    Some(path) => path,
                    None => continue,
                },
                // Stdin, which a tool call doesn't have.
                _ if raw.is_empty() || raw == "-" => return Err("no data on stdin; pass a file's path".into()),
                Rule::Save => {
                    let path = self.new_file(&raw)?;
                    saves.0.push(path.clone());
                    path
                }
                Rule::Share | Rule::Publish => {
                    let (path, bytes) = self.existing_file(&raw)?;
                    if *rule == Rule::Publish || !path.starts_with(self.root()?) {
                        self.approve(tool, &path, bytes, arguments)?;
                    }
                    path
                }
            };
            let path = path
                .into_os_string()
                .into_string()
                .map_err(|_| "the path is not UTF-8".to_owned())?;
            arguments.insert((*name).to_owned(), Value::String(path));
        }
        Ok(saves)
    }

    /// The folder, made on first use, with every link in its path resolved.
    fn root(&self) -> Result<PathBuf, String> {
        let shown = self.dir.display();
        if !self.dir.is_absolute() {
            return Err(format!("`mcp.files_dir` must be an absolute path, not {shown}"));
        }
        make_private_dir(&self.dir).map_err(|error| format!("cannot make the files folder {shown}: {error}"))?;
        let root = fs::canonicalize(&self.dir).map_err(|error| format!("cannot open {shown}: {error}"))?;
        // The home folder (or one above it) would let a call write anywhere.
        let home = self.home.as_ref().and_then(|home| fs::canonicalize(home).ok());
        if root.parent().is_none() || home.is_some_and(|home| home.starts_with(&root)) {
            return Err(format!(
                "`mcp.files_dir` is {shown}, which holds your whole home folder; the user should set a folder of its own"
            ));
        }
        Ok(root)
    }

    /// `raw` as an absolute path: relative ones are in the folder.
    fn absolute(&self, raw: &str) -> Result<PathBuf, String> {
        Ok(self.root()?.join(expand(raw, self.home.as_deref())))
    }

    /// The contact card in the folder that `raw` names, such as the one
    /// `contact_export` just saved. Anything else `raw` can be stays as given.
    fn card(&self, raw: &str) -> Option<PathBuf> {
        let path = self.absolute(raw).ok().filter(|path| path.is_file())?;
        let is_card = raw.to_ascii_lowercase().ends_with(".vcf")
            || fs::read_to_string(&path).is_ok_and(|text| text.contains("BEGIN:VCARD"));
        is_card.then_some(path)
    }

    /// A file to share: its real path (links and `..` resolved) and size.
    fn existing_file(&self, raw: &str) -> Result<(PathBuf, u64), String> {
        let asked = self.absolute(raw)?;
        let path = fs::canonicalize(&asked).map_err(|error| format!("cannot read {}: {error}", asked.display()))?;
        let meta = fs::metadata(&path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
        if !meta.is_file() {
            return Err(format!("{} is not a file", path.display()));
        }
        Ok((path, meta.len()))
    }

    /// A new, empty file in the folder, taken by its name so no other call
    /// can have it. Missing subfolders are made.
    fn new_file(&self, raw: &str) -> Result<PathBuf, String> {
        let root = self.root()?;
        let outside = || {
            format!(
                "files from tools are saved only in {}; pass a name in it (the user can move the file)",
                root.display()
            )
        };
        let asked = self.absolute(raw)?;
        // Taken literally before anything is made: `..` could climb out.
        if asked.components().any(|part| part == Component::ParentDir) {
            return Err(outside());
        }
        let name = asked.file_name().ok_or_else(outside)?.to_owned();
        let parent = asked.parent().ok_or_else(outside)?;
        // The nearest folder that exists decides, with its links resolved, so
        // no subfolder is ever made outside.
        let nearest = parent
            .ancestors()
            .find_map(|dir| fs::canonicalize(dir).ok())
            .ok_or_else(outside)?;
        if !nearest.starts_with(&root) {
            return Err(outside());
        }
        let cannot = |error: io::Error| format!("cannot write {}: {error}", asked.display());
        fs::create_dir_all(parent).map_err(cannot)?;
        let parent = fs::canonicalize(parent).map_err(cannot)?;
        if !parent.starts_with(&root) {
            return Err(outside());
        }
        let path = parent.join(name);
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(format!("{} already exists; pick another name", path.display()))
            }
            Err(error) => Err(cannot(error)),
        }
    }

    /// Asks the user, on their phone, about this one file. Ok only on Allow.
    fn approve(&self, tool: &str, path: &Path, bytes: u64, arguments: &mut Map<String, Value>) -> Result<(), String> {
        let refused = |why: String| format!("not sent: {} needs the user's approval, and {why}", path.display());
        let approver = match self.approver.as_deref().map(str::trim) {
            None | Some("") => {
                return Err(refused(
                    "no phone is set up to ask. The user can run `idfon config set ask.peer PEER` in a terminal \
                     (PEER: the idfon app on their phone), then restart this server"
                        .into(),
                ))
            }
            // Contacts can be renamed and replaced by a tool call; an id can't.
            Some(peer) if !is_id(peer) => {
                return Err(refused(format!(
                    "`ask.peer` names a contact instead of holding its id. The user can run `idfon config set \
                     ask.peer {}` again in a terminal, which saves the id, then restart this server",
                    visible(peer)
                )))
            }
            Some(id) => id.to_owned(),
        };
        // The call goes to the contact shown, whatever its name means later.
        let recipient = match arguments.get("peer").and_then(Value::as_str) {
            Some(reference) => {
                let (id, name) = self.people.contact(reference).map_err(|error| error.to_string())?;
                arguments.insert("peer".into(), Value::String(id.clone()));
                Some((id, name))
            }
            None => None,
        };
        let question = question(tool, path, bytes, recipient.as_ref(), arguments);
        let _turn = self.asking.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.people
            .ask(&approver, &question, APPROVAL_TIMEOUT)
            .map_err(|error| refused(format!("did not get it: {error}")))
    }
}

/// The names a call took for its saves. A command that fails leaves its file
/// empty: [`Saves::settle`] removes it, so the name is free again.
#[derive(Debug, Default)]
pub struct Saves(Vec<PathBuf>);

impl Saves {
    pub fn settle(self, failed: bool) {
        for path in self.0.into_iter().filter(|_| failed) {
            if fs::metadata(&path).is_ok_and(|meta| meta.len() == 0) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn question(
    tool: &str,
    path: &Path,
    bytes: u64,
    recipient: Option<&(String, String)>,
    arguments: &Map<String, Value>,
) -> Question {
    let name = visible(&path.file_name().unwrap_or_default().to_string_lossy());
    let title = match recipient {
        Some((_, contact)) => format!("Send {name} to {}?", visible(contact)),
        None if tool == "publish" => format!("Publish {name} on the web?"),
        None if tool == "live_publish" => format!("Broadcast {name}?"),
        None => format!("Share {name} with anyone who has its ticket?"),
    };
    let mut detail = format!(
        "An AI agent on your computer asks. File: {} ({}).",
        visible(&path.to_string_lossy()),
        human_bytes(bytes)
    );
    if let Some((id, _)) = recipient {
        detail.push_str(&format!(" Contact id: {}.", id.chars().take(12).collect::<String>()));
    }
    if tool == "publish" {
        if let Some(name) = arguments.get("name").and_then(Value::as_str) {
            detail.push_str(&format!(" Published as: {}.", visible(name)));
        }
        if arguments.get("permanent").and_then(Value::as_bool) == Some(true) {
            detail.push_str(" It never expires.");
        }
    }
    Question { title, detail }
}

/// A saved contact's id: its public key, 64 hex digits.
pub fn is_id(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// `text` with what could disguise it on the phone (line breaks, invisible
/// and direction-changing characters) spelled out.
fn visible(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            let hidden = c.is_control()
                || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                    | '\u{2060}'..='\u{206f}' | '\u{feff}');
            let (plain, escaped) = if hidden {
                (None, Some(c.escape_unicode()))
            } else {
                (Some(c), None)
            };
            plain.into_iter().chain(escaped.into_iter().flatten())
        })
        .collect()
}

fn human_bytes(bytes: u64) -> String {
    match bytes {
        1 => "1 byte".into(),
        0..=999 => format!("{bytes} bytes"),
        1_000..=999_999 => format!("{:.1} KB", bytes as f64 / 1e3),
        1_000_000..=999_999_999 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

/// `~/x` in the home folder (there is no shell to do it); else as given.
fn expand(path: &str, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix("~/"), home) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn make_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const PHONE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const BOB: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// Answers every question the same way, and keeps them.
    struct Phone {
        allow: bool,
        asked: Mutex<Vec<(String, Question)>>,
    }

    impl People for Phone {
        fn contact(&self, reference: &str) -> io::Result<(String, String)> {
            match reference {
                "bob" => Ok((BOB.into(), "Bob\u{202e}\nLee".into())),
                other => Err(io::Error::other(format!("no peer named {other:?}"))),
            }
        }

        fn ask(&self, approver: &str, question: &Question, _: Duration) -> io::Result<()> {
            self.asked.lock().unwrap().push((approver.to_owned(), question.clone()));
            if self.allow {
                Ok(())
            } else {
                Err(io::Error::other("denied by phone"))
            }
        }
    }

    struct Setup {
        base: PathBuf,
        files: Files<Phone>,
    }

    impl Setup {
        /// A home folder with a secret in it, and the files folder beside it.
        fn new(approver: Option<&str>, allow: bool) -> Self {
            // carried-state: scope=launch, ends=process exit; numbers this test run's folders
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let base = std::env::temp_dir().join(format!(
                "idfon-mcp-files-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&base);
            fs::create_dir_all(base.join("home/.ssh")).unwrap();
            let base = fs::canonicalize(base).unwrap();
            fs::write(base.join("home/.ssh/id"), "secret").unwrap();
            let phone = Phone {
                allow,
                asked: Mutex::new(Vec::new()),
            };
            let home = base.join("home");
            let files = Files::new(home.join("idfon-files"), Some(home), approver.map(str::to_owned), phone);
            files.root().unwrap();
            Self { base, files }
        }

        fn dir(&self) -> PathBuf {
            self.base.join("home/idfon-files")
        }

        fn secret(&self) -> String {
            self.base.join("home/.ssh/id").display().to_string()
        }

        fn asked(&self) -> Vec<(String, Question)> {
            self.files.people.asked.lock().unwrap().clone()
        }

        /// The arguments after the check, or why it refused.
        fn check(&self, tool: &str, arguments: Value) -> Result<Value, String> {
            let mut arguments = arguments.as_object().unwrap().clone();
            self.files.check(tool, &mut arguments)?;
            Ok(Value::Object(arguments))
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    /// `contact_export` saves `carol.vcf` in the folder; the import that
    /// names it the same way must find it there.
    #[test]
    fn a_card_in_the_folder_is_found_by_its_name() {
        let setup = Setup::new(None, false);
        let card = "BEGIN:VCARD\nFN:Carol\nEND:VCARD\n";
        fs::write(setup.dir().join("carol.vcf"), card).unwrap();
        fs::write(setup.dir().join("dave"), card).unwrap();
        fs::write(setup.dir().join("bob"), "not a card").unwrap();
        for (tool, arg) in [("contact_import", "file"), ("peer_add", "input")] {
            for name in ["carol.vcf", "dave"] {
                let checked = setup.check(tool, json!({ arg: name })).unwrap();
                assert_eq!(checked[arg], json!(setup.dir().join(name)), "{tool}");
            }
            // A link, an id, a path elsewhere: as given, and nobody is asked.
            for other in ["bob", "idfon://add/eyJ2IjoxfQ", BOB, "/tmp/other.vcf", "missing.vcf"] {
                assert_eq!(setup.check(tool, json!({ arg: other })).unwrap()[arg], other, "{tool}");
            }
        }
        assert!(setup.asked().is_empty());
    }

    #[test]
    fn a_file_in_the_folder_goes_without_asking() {
        let setup = Setup::new(None, false);
        fs::write(setup.dir().join("a.txt"), "hi").unwrap();
        let real = setup.dir().join("a.txt").display().to_string();
        for path in ["a.txt", "~/idfon-files/a.txt", real.as_str()] {
            let checked = setup.check("send", json!({"peer": "bob", "file": path})).unwrap();
            assert_eq!(checked, json!({"peer": "bob", "file": real}), "{path}");
        }
        assert!(setup.asked().is_empty());
    }

    #[test]
    fn any_other_file_needs_an_allow() {
        for (tool, extra) in [
            ("send", json!({"peer": "bob"})),
            ("call", json!({"peer": "bob"})),
            ("put", json!({})),
            ("live_publish", json!({})),
        ] {
            let denied = Setup::new(Some(PHONE), false);
            let mut arguments = extra.clone();
            arguments["file"] = json!(denied.secret());
            let error = denied.check(tool, arguments).unwrap_err();
            assert!(error.contains("denied by phone"), "{tool}: {error}");
            assert_eq!(denied.asked().len(), 1, "{tool}");

            let allowed = Setup::new(Some(PHONE), true);
            let mut arguments = extra.clone();
            arguments["file"] = json!(allowed.secret());
            let checked = allowed.check(tool, arguments).unwrap();
            assert_eq!(checked["file"], allowed.secret(), "{tool}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn links_and_dots_do_not_hide_an_outside_file() {
        let setup = Setup::new(Some(PHONE), false);
        std::os::unix::fs::symlink(setup.secret(), setup.dir().join("innocent.txt")).unwrap();
        std::os::unix::fs::symlink(setup.base.join("home/.ssh"), setup.dir().join("docs")).unwrap();
        for path in ["innocent.txt", "docs/id", "../.ssh/id"] {
            assert!(
                setup.check("send", json!({"peer": "bob", "file": path})).is_err(),
                "{path}"
            );
        }
        let asked = setup.asked();
        assert_eq!(asked.len(), 3);
        for (_, question) in asked {
            assert!(question.detail.contains(&setup.secret()), "{}", question.detail);
        }
    }

    #[test]
    fn the_question_names_the_file_and_the_call_goes_to_the_contact_it_named() {
        let setup = Setup::new(Some(PHONE), true);
        let checked = setup
            .check("send", json!({"peer": "bob", "file": setup.secret()}))
            .unwrap();
        assert_eq!(checked["peer"], BOB, "a rename while the user decides changes nothing");
        let (approver, question) = setup.asked().remove(0);
        assert_eq!(approver, PHONE);
        assert_eq!(question.title, "Send id to Bob\\u{202e}\\u{a}Lee?");
        assert!(question.detail.contains(&setup.secret()), "{}", question.detail);
        assert!(question.detail.contains("(6 bytes)"), "{}", question.detail);
        assert!(question.detail.contains(&BOB[..12]), "{}", question.detail);
    }

    #[test]
    fn without_an_approver_by_id_the_answer_is_no() {
        for (approver, hint) in [
            (None, "ask.peer PEER"),
            (Some(""), "ask.peer PEER"),
            (Some("phone"), "ask.peer phone"),
        ] {
            let setup = Setup::new(approver, true);
            let error = setup.check("put", json!({"file": setup.secret()})).unwrap_err();
            assert!(error.contains(hint), "{error}");
            assert!(setup.asked().is_empty(), "nobody else is asked");
        }
    }

    #[test]
    fn publish_always_asks() {
        let setup = Setup::new(Some(PHONE), false);
        fs::write(setup.dir().join("page.html"), "<p>").unwrap();
        let call = json!({"file": "page.html", "name": "site/page.html", "permanent": true});
        assert!(setup.check("publish", call).is_err());
        let (_, question) = setup.asked().remove(0);
        assert_eq!(question.title, "Publish page.html on the web?");
        assert!(question.detail.contains("site/page.html"), "{}", question.detail);
        assert!(question.detail.contains("never expires"), "{}", question.detail);
    }

    #[test]
    fn saves_land_in_the_folder_on_a_new_name() {
        let setup = Setup::new(Some(PHONE), true);
        let checked = setup
            .check("get", json!({"ticket": "t", "out": "new/copy.txt"}))
            .unwrap();
        let path = setup.dir().join("new/copy.txt");
        assert_eq!(checked["out"], path.display().to_string());
        // The name is taken at once, so two calls can't share it.
        let error = setup
            .check("get", json!({"ticket": "t", "out": "new/copy.txt"}))
            .unwrap_err();
        assert!(error.contains("already exists"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn saves_anywhere_else_are_refused_and_never_asked_about() {
        let setup = Setup::new(Some(PHONE), true);
        std::os::unix::fs::symlink(setup.base.join("home"), setup.dir().join("up")).unwrap();
        std::os::unix::fs::symlink(setup.base.join("home/.zshenv"), setup.dir().join("dangling")).unwrap();
        for tool in ["recv", "get", "live_watch", "answer", "contact_export", "fetch"] {
            for path in [
                "~/.zshrc",
                "../.zshrc",
                "new/../../.zshrc",
                "up/.zshrc",
                "up/new/.zshrc",
                "dangling",
                "..",
                "/",
            ] {
                assert!(setup.check(tool, json!({"out": path})).is_err(), "{tool} {path}");
            }
            assert!(setup.check(tool, json!({"out": setup.secret()})).is_err());
        }
        assert!(setup.asked().is_empty());
        let mut left: Vec<_> = fs::read_dir(setup.base.join("home"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [".ssh", "idfon-files"], "nothing was made outside");
        assert_eq!(fs::read_to_string(setup.secret()).unwrap(), "secret");
    }

    #[test]
    fn a_failed_save_frees_its_name() {
        let setup = Setup::new(None, false);
        let mut arguments = json!({"out": "copy.txt"}).as_object().unwrap().clone();
        let saves = setup.files.check("recv", &mut arguments).unwrap();
        let path = setup.dir().join("copy.txt");
        assert!(path.exists());
        saves.settle(true);
        assert!(!path.exists());
        // What did arrive stays.
        let saves = setup.files.check("recv", &mut arguments).unwrap();
        fs::write(&path, "part").unwrap();
        saves.settle(true);
        assert!(path.exists());
    }

    #[test]
    fn stdin_is_not_a_file() {
        let setup = Setup::new(Some(PHONE), true);
        for path in ["", "-"] {
            let error = setup.check("send", json!({"peer": "bob", "file": path})).unwrap_err();
            assert!(error.contains("no data on stdin"), "{error}");
        }
    }

    #[test]
    fn the_folder_cannot_be_the_home_folder_or_above_it() {
        let setup = Setup::new(None, false);
        let home = setup.base.join("home");
        for dir in [
            home.clone(),
            setup.base.clone(),
            PathBuf::from("/"),
            PathBuf::from("files"),
        ] {
            let phone = Phone {
                allow: true,
                asked: Mutex::new(Vec::new()),
            };
            let files = Files::new(dir.clone(), Some(home.clone()), None, phone);
            assert!(files.root().is_err(), "{}", dir.display());
        }
    }
}
