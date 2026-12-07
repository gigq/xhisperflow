//! Ducks audio inside the apps that are playing it, for outputs with no
//! volume control of their own (USB DACs, HDMI): Music and Spotify through
//! their scriptable volume, Safari and Chrome by turning down the media
//! elements in their tabs.

#[allow(deprecated)]
use cocoa::base::{id, nil};
#[allow(deprecated)]
use cocoa::foundation::{NSAutoreleasePool, NSString};
use objc::{class, msg_send, sel, sel_impl};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Long enough for a busy app to answer, short enough that an unanswered
/// permission prompt does not hold a later recording's ducking back for long.
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Player,
    Safari,
    Chromium,
}

#[derive(Clone, Copy)]
struct App {
    name: &'static str,
    bundle_id: &'static str,
    kind: Kind,
}

const APPS: &[App] = &[
    App {
        name: "Music",
        bundle_id: "com.apple.Music",
        kind: Kind::Player,
    },
    App {
        name: "Spotify",
        bundle_id: "com.spotify.client",
        kind: Kind::Player,
    },
    App {
        name: "Safari",
        bundle_id: "com.apple.Safari",
        kind: Kind::Safari,
    },
    App {
        name: "Chrome",
        bundle_id: "com.google.Chrome",
        kind: Kind::Chromium,
    },
];

// Both run in the page and are embedded in an AppleScript string literal, so
// they must not contain double quotes or backslashes. The ducked level is
// remembered on the element itself, which keeps the restore stateless and
// lets a later duck pick up from one whose restore never ran.
const DUCK_MEDIA_JS: &str = "(function(f){var n=0;document.querySelectorAll('video,audio').forEach(function(m){if(m.paused||m.muted)return;var s=m.__xhisperflowDuck;var o=s&&Math.abs(m.volume-s.d)<0.011?s.o:m.volume;if(!(o>0))return;m.volume=o*f;m.__xhisperflowDuck={o:o,d:m.volume};n++});return n})(FACTOR)";
const RESTORE_MEDIA_JS: &str = "(function(){var n=0;document.querySelectorAll('video,audio').forEach(function(m){var s=m.__xhisperflowDuck;if(!s)return;delete m.__xhisperflowDuck;if(Math.abs(m.volume-s.d)<0.011){m.volume=s.o;n++}});return n})()";

static LOGGED: Mutex<Option<HashSet<String>>> = Mutex::new(None);
static WORKER: OnceLock<Sender<Job>> = OnceLock::new();
static NEXT_DUCK: AtomicU64 = AtomicU64::new(0);

/// Holds scriptable apps' volume down until it is dropped. The scripting runs
/// on a worker thread, so neither engaging nor dropping blocks the caller.
pub(super) struct AppDuck {
    id: u64,
}

struct Restore {
    app: App,
    script: String,
}

enum Job {
    Duck {
        id: u64,
        apps: Vec<App>,
        factor: f32,
    },
    Restore(u64),
    Flush(Sender<()>),
}

impl AppDuck {
    pub(super) fn engage(percent: f32) -> Option<Self> {
        let apps: Vec<App> = APPS
            .iter()
            .copied()
            .filter(|app| is_running(app.bundle_id))
            .collect();
        if apps.is_empty() {
            return None;
        }
        let id = NEXT_DUCK.fetch_add(1, Ordering::Relaxed);
        let factor = (1.0 - percent.clamp(0.0, 100.0) / 100.0).clamp(0.0, 1.0);
        worker().send(Job::Duck { id, apps, factor }).ok()?;
        Some(Self { id })
    }
}

impl Drop for AppDuck {
    fn drop(&mut self) {
        let _ = worker().send(Job::Restore(self.id));
    }
}

/// Blocks until every dropped duck has put its apps' volume back.
pub(super) fn wait_for_restores() {
    let Some(worker) = WORKER.get() else {
        return;
    };
    let (done, flushed) = mpsc::channel();
    if worker.send(Job::Flush(done)).is_ok() {
        let _ = flushed.recv();
    }
}

/// One thread takes the jobs in order, so a restore always lands before the
/// next recording's duck reads the volume it is about to lower.
fn worker() -> &'static Sender<Job> {
    WORKER.get_or_init(|| {
        let (jobs, queue) = mpsc::channel();
        thread::spawn(move || {
            let mut held: HashMap<u64, Vec<Restore>> = HashMap::new();
            for job in queue {
                match job {
                    Job::Duck { id, apps, factor } => {
                        held.insert(id, duck_apps(apps, factor));
                    }
                    Job::Restore(id) => restore_apps(held.remove(&id).unwrap_or_default()),
                    Job::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        jobs
    })
}

fn duck_apps(apps: Vec<App>, factor: f32) -> Vec<Restore> {
    thread::scope(|scope| {
        let workers: Vec<_> = apps
            .into_iter()
            .map(|app| scope.spawn(move || duck_app(app, factor)))
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().ok().flatten())
            .collect()
    })
}

fn restore_apps(restores: Vec<Restore>) {
    thread::scope(|scope| {
        for restore in &restores {
            scope.spawn(move || {
                if let Err(err) = run_script(&restore.script) {
                    log_once(restore.app, &err);
                }
            });
        }
    });
}

fn duck_app(app: App, factor: f32) -> Option<Restore> {
    let output = run_script(&duck_script(app, factor));
    let script = match app.kind {
        Kind::Player => {
            let (original, ducked) =
                parse_player_duck(&output.map_err(|err| log_once(app, &err)).ok()?)?;
            player_restore_script(app, original, ducked)
        }
        Kind::Safari | Kind::Chromium => match output {
            Ok(output) => {
                let (ducked, error) = parse_browser_duck(&output);
                if let Some(error) = error {
                    log_once(app, error);
                }
                if ducked == 0 {
                    return None;
                }
                browser_script(app, RESTORE_MEDIA_JS)
            }
            // The scan may have got partway; the restore only touches what
            // it finds marked as ducked.
            Err(err) => {
                log_once(app, &err);
                browser_script(app, RESTORE_MEDIA_JS)
            }
        },
    };
    Some(Restore { app, script })
}

fn duck_script(app: App, factor: f32) -> String {
    match app.kind {
        Kind::Player => format!(
            "tell application id \"{id}\"\n\
             \tif player state is not playing then return \"\"\n\
             \tset v to sound volume\n\
             \tset d to (v * {factor:.4}) div 1\n\
             \tif d >= v then return \"\"\n\
             \tset sound volume to d\n\
             \treturn (v as text) & \" \" & ((sound volume) as text)\n\
             end tell",
            id = app.bundle_id,
        ),
        Kind::Safari | Kind::Chromium => browser_script(
            app,
            &DUCK_MEDIA_JS.replace("FACTOR", &format!("{factor:.4}")),
        ),
    }
}

fn player_restore_script(app: App, original: u32, ducked: u32) -> String {
    // Leave the volume alone if it was changed while we held it down.
    format!(
        "tell application id \"{id}\"\n\
         \tset c to sound volume\n\
         \tif c >= {low} and c <= {high} then set sound volume to {original}\n\
         end tell",
        id = app.bundle_id,
        low = ducked.saturating_sub(1),
        high = ducked + 1,
    )
}

/// Runs `js` in every tab and returns the summed results on the first line and
/// the first error, if any, on the second.
fn browser_script(app: App, js: &str) -> String {
    let run_js = match app.kind {
        Kind::Safari => "do JavaScript js in t",
        _ => "execute t javascript js",
    };
    format!(
        "set js to \"{js}\"\n\
         set n to 0\n\
         set firstError to \"\"\n\
         tell application id \"{id}\"\n\
         \trepeat with w in windows\n\
         \t\trepeat with t in tabs of w\n\
         \t\t\ttry\n\
         \t\t\t\tset r to {run_js}\n\
         \t\t\t\tif r is not missing value then set n to n + (r as integer)\n\
         \t\t\ton error e\n\
         \t\t\t\tif firstError is \"\" then set firstError to e\n\
         \t\t\tend try\n\
         \t\tend repeat\n\
         \tend repeat\n\
         end tell\n\
         return (n as text) & linefeed & firstError",
        id = app.bundle_id,
    )
}

/// Parses a player's `"<original> <ducked>"` reply; empty means not ducked.
fn parse_player_duck(output: &str) -> Option<(u32, u32)> {
    let mut parts = output.split_whitespace();
    let original = parts.next()?.parse().ok()?;
    let ducked = parts.next()?.parse().ok()?;
    Some((original, ducked))
}

/// Parses a browser's reply into the number of media elements ducked and the
/// first per-tab error.
fn parse_browser_duck(output: &str) -> (u32, Option<&str>) {
    let mut lines = output.lines();
    let ducked = lines
        .next()
        .and_then(|count| count.trim().parse().ok())
        .unwrap_or(0);
    let error = lines
        .next()
        .map(str::trim)
        .filter(|error| !error.is_empty());
    (ducked, error)
}

fn run_script(script: &str) -> Result<String, String> {
    let mut child = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("could not run osascript: {err}"))?;
    let deadline = Instant::now() + SCRIPT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("no answer (is a permission prompt waiting?)".to_string());
            }
            Err(err) => return Err(format!("could not wait for osascript: {err}")),
        }
    };
    let read = |pipe: Option<&mut dyn Read>| {
        let mut text = String::new();
        if let Some(pipe) = pipe {
            let _ = pipe.read_to_string(&mut text);
        }
        text.trim().to_string()
    };
    if status.success() {
        Ok(read(
            child.stdout.as_mut().map(|pipe| pipe as &mut dyn Read),
        ))
    } else {
        Err(read(
            child.stderr.as_mut().map(|pipe| pipe as &mut dyn Read),
        ))
    }
}

/// Notes a scripting problem in the log, once per distinct message per launch,
/// so a missing permission is findable without repeating on every recording.
fn log_once(app: App, message: &str) {
    let line = format!("Audio duck: {}: {}", app.name, message.trim());
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if !logged.get_or_insert_with(HashSet::new).insert(line.clone()) {
        return;
    }
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(crate::app::LOG_PATH)
    {
        let _ = writeln!(file, "{line}");
    }
}

fn is_running(bundle_id: &str) -> bool {
    #[allow(deprecated)]
    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let identifier = NSString::alloc(nil).init_str(bundle_id);
        let apps: id = msg_send![
            class!(NSRunningApplication),
            runningApplicationsWithBundleIdentifier: identifier
        ];
        let count: usize = msg_send![apps, count];
        let _: () = msg_send![identifier, release];
        pool.drain();
        count > 0
    }
}

#[cfg(test)]
mod tests {
    use super::{
        APPS, DUCK_MEDIA_JS, Kind, RESTORE_MEDIA_JS, browser_script, duck_script,
        parse_browser_duck, parse_player_duck, player_restore_script,
    };

    fn app(kind: Kind) -> super::App {
        *APPS.iter().find(|app| app.kind == kind).unwrap()
    }

    #[test]
    fn page_scripts_embed_safely_in_an_applescript_string() {
        for js in [DUCK_MEDIA_JS, RESTORE_MEDIA_JS] {
            assert!(!js.contains('"') && !js.contains('\\') && !js.contains('\n'));
        }
    }

    #[test]
    fn duck_scripts_carry_the_remaining_volume_factor() {
        let player = duck_script(app(Kind::Player), 0.2);
        assert!(player.contains("tell application id \"com.apple.Music\""));
        assert!(player.contains("set d to (v * 0.2000) div 1"));
        assert!(player.contains("if player state is not playing then return \"\""));

        let safari = duck_script(app(Kind::Safari), 0.2);
        assert!(safari.contains("do JavaScript js in t"));
        assert!(safari.contains("})(0.2000)\""));
        assert!(!safari.contains("FACTOR"));

        let chrome = duck_script(app(Kind::Chromium), 0.0);
        assert!(chrome.contains("execute t javascript js"));
        assert!(chrome.contains("})(0.0000)\""));
    }

    #[test]
    fn restore_scripts_only_undo_our_own_change() {
        let player = player_restore_script(app(Kind::Player), 80, 16);
        assert!(player.contains("if c >= 15 and c <= 17 then set sound volume to 80"));
        let silenced = player_restore_script(app(Kind::Player), 80, 0);
        assert!(silenced.contains("if c >= 0 and c <= 1 then set sound volume to 80"));
        let browser = browser_script(app(Kind::Chromium), RESTORE_MEDIA_JS);
        assert!(browser.contains("Math.abs(m.volume-s.d)<0.011"));
    }

    #[test]
    fn parses_script_replies() {
        assert_eq!(parse_player_duck("80 16"), Some((80, 16)));
        assert_eq!(parse_player_duck(""), None);
        assert_eq!(parse_player_duck("80"), None);
        assert_eq!(parse_browser_duck("2\n"), (2, None));
        assert_eq!(parse_browser_duck("2"), (2, None));
        assert_eq!(parse_browser_duck(""), (0, None));
        assert_eq!(
            parse_browser_duck("0\nYou must enable 'Allow JavaScript from Apple Events'"),
            (
                0,
                Some("You must enable 'Allow JavaScript from Apple Events'")
            )
        );
    }
}
