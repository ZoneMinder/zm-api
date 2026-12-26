//! The ZoneMinder block of the web user's crontab, which is how ZoneMinder
//! 1.39.42+ runs scheduled monitor actions and 1.39.43+ runs `CronJobs`:
//! there is no daemon, cron does the timing. A port of ZoneMinder's
//! `web/includes/CronTab.php`, `Command.php` and the `cronLine()` methods of
//! `MonitorAction.php` / `CronJob.php`, so a row saved through this API ends up
//! in the crontab exactly as one saved through ZoneMinder's own web UI.
//!
//! The crontab is a projection of the two tables: [`rebuild`] regenerates the
//! whole block after any change to either, as ZoneMinder does. Only the block
//! between the markers is ZoneMinder's; every other line is someone else's and
//! is kept byte for byte.
//!
//! It is the **web user's** crontab (`ZM_WEB_USER`). zm-api running as another
//! account would write a second block into its own crontab, and since each
//! block holds every row, every job would run twice; so the rebuild is skipped,
//! with a warning, unless zm-api runs as that user.

use std::process::Stdio;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tracing::{debug, error, warn};
use utoipa::ToSchema;

use crate::entity::{cron_jobs, monitor_actions, monitors};
use crate::server::state::AppState;

pub const BEGIN: &str = "# BEGIN ZoneMinder scheduled actions - do not edit, managed by ZoneMinder";
pub const END: &str = "# END ZoneMinder scheduled actions";

/// What [`rebuild`] did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum CrontabState {
    /// The block now holds `lines`.
    Installed,
    /// Not written: zm-api is not running as ZoneMinder's web user.
    Skipped,
    /// `crontab` could not be read or written; the block is unchanged.
    Failed,
}

#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CrontabStatus {
    pub state: CrontabState,
    /// The lines in ZoneMinder's block, when installed.
    pub lines: Vec<String>,
    /// Why it was skipped or failed, or which lines `crontab` refused when the
    /// others were installed.
    pub message: Option<String>,
}

// ---------------------------------------------------------------------------
// Pure rules (CronTab.php, Command.php)
// ---------------------------------------------------------------------------

/// Whether `spec` is a cron schedule safe to write (`cronScheduleIsValid`).
///
/// Deliberately strict: the five standard fields with `*`, lists, ranges and
/// steps, nothing else. No newline, carriage return or `%` (where cron ends
/// the command), no named days or months, at most 64 characters (the column).
///
/// Only the characters a schedule is made of get through, and only space and
/// tab separate fields. cron knows no other separator, so any other white
/// space would end up inside a field, and `crontab` refuses the whole file for
/// one bad field.
pub fn schedule_is_valid(spec: &str) -> bool {
    let allowed = |b: u8| b.is_ascii_digit() || b"*,-/ \t".contains(&b);
    if spec.len() > 64 || !spec.bytes().all(allowed) {
        return false;
    }
    let fields: Vec<&str> = schedule_fields(spec).collect();
    if fields.len() != 5 {
        return false;
    }
    // minute, hour, day of month, month, day of week
    const RANGES: [(u32, u32); 5] = [(0, 59), (0, 23), (1, 31), (1, 12), (0, 7)];
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let num = |s: &str| s.parse::<u32>().ok();
    for (field, (lo, hi)) in fields.iter().zip(RANGES) {
        for item in field.split(',') {
            if item.is_empty() {
                return false;
            }
            let mut item = item;
            if let Some((base, step)) = item.split_once('/') {
                if step.contains('/') || !digits(step) || num(step).unwrap_or(0) < 1 {
                    return false;
                }
                // cron rejects a step after a plain number: 5/10 is not 5-59/10.
                if base != "*" && !base.contains('-') {
                    return false;
                }
                item = base;
            }
            if item == "*" {
                continue;
            }
            if let Some((from, to)) = item.split_once('-') {
                if to.contains('-') || !digits(from) || !digits(to) {
                    return false;
                }
                match (num(from), num(to)) {
                    (Some(f), Some(t)) if f >= lo && t <= hi && f <= t => continue,
                    _ => return false,
                }
            }
            match digits(item).then(|| num(item)).flatten() {
                Some(v) if v >= lo && v <= hi => {}
                _ => return false,
            }
        }
    }
    true
}

fn schedule_fields(spec: &str) -> impl Iterator<Item = &str> {
    spec.split([' ', '\t']).filter(|f| !f.is_empty())
}

/// `spec` as it is written to the crontab: its five fields with one space
/// between them, or `None` when it is not a schedule. The line is built from
/// the parsed fields and never from the stored text, which something other
/// than this API may have written.
pub fn canonical_schedule(spec: &str) -> Option<String> {
    schedule_is_valid(spec).then(|| schedule_fields(spec).collect::<Vec<_>>().join(" "))
}

/// Whether `command` keeps to its own crontab line and means in cron what it
/// means to whoever typed it (`cronCommandIsValid`). The command itself is not
/// judged: no newline or carriage return, every `%` escaped as `\%`, and no
/// trailing lone backslash (which would escape the space before the marker
/// comment).
pub fn command_is_valid(command: &str) -> bool {
    let command = command.trim();
    if command.is_empty() || command.contains(['\r', '\n']) {
        return false;
    }
    if command.replace("\\\\", "").replace("\\%", "").contains('%') {
        return false;
    }
    let trailing = command.bytes().rev().take_while(|&b| b == b'\\').count();
    trailing % 2 == 0
}

/// What lets one shell command start another; refused outright while
/// `ZM_ALLOWED_COMMANDS` is in force (`ZM_COMMAND_CHAINING`).
pub const CHAINING: [&str; 7] = [";", "|", "&", "`", "$(", "<(", ">("];

/// The program a command invokes: its first word, quotes removed
/// (`commandProgram`).
pub fn command_program(command: &str) -> Option<&str> {
    let command = command.trim();
    let first = command.chars().next()?;
    if first == '"' || first == '\'' {
        let rest = &command[1..];
        let end = rest.find(first)?;
        return Some(&rest[..end]).filter(|p| !p.is_empty());
    }
    command.split_whitespace().next()
}

/// Whether `command` may run under `ZM_ALLOWED_COMMANDS` = `allowed`
/// (`commandIsAllowed`). An empty list means no restriction, as ZoneMinder has
/// always been; otherwise the program must be listed exactly and the command
/// must not chain another.
pub fn command_is_allowed(command: &str, allowed: &str) -> bool {
    let list: Vec<&str> = allowed
        .split(',')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    if list.is_empty() {
        return true;
    }
    if CHAINING.iter().any(|c| command.contains(c)) || command.contains(['\r', '\n']) {
        return false;
    }
    command_program(command).is_some_and(|p| list.contains(&p))
}

/// Replace ZoneMinder's block in `existing` with `lines`, leaving every other
/// line as it was (`cronSpliceBlock`). No `lines` removes the block; a crontab
/// without one gains it at the end; a begin marker with no end (an interrupted
/// write) is dropped rather than allowed to swallow the lines after it.
pub fn splice_block(existing: &str, lines: &[String]) -> String {
    let existing = existing.replace("\r\n", "\n");
    let mut before: Vec<&str> = Vec::new();
    let mut after: Vec<&str> = Vec::new();
    let (mut seen_begin, mut seen_end) = (false, false);
    for line in existing.split('\n') {
        if !seen_begin && line.trim() == BEGIN {
            seen_begin = true;
            continue;
        }
        if seen_begin && !seen_end {
            if line.trim() == END {
                seen_end = true;
            }
            continue;
        }
        if seen_begin {
            after.push(line);
        } else {
            before.push(line);
        }
    }
    if seen_begin && !seen_end {
        before = existing.split('\n').filter(|l| l.trim() != BEGIN).collect();
        after.clear();
    }
    while before.last().is_some_and(|l| l.trim().is_empty()) {
        before.pop();
    }
    while after.first().is_some_and(|l| l.trim().is_empty()) {
        after.remove(0);
    }
    let mut out: Vec<&str> = before;
    if !lines.is_empty() {
        if !out.is_empty() {
            out.push("");
        }
        out.push(BEGIN);
        out.extend(lines.iter().map(String::as_str));
        out.push(END);
    }
    out.extend(after);
    while out.last().is_some_and(|l| l.trim().is_empty()) {
        out.pop();
    }
    if out.is_empty() {
        return String::new();
    }
    out.join("\n") + "\n"
}

/// The `zmcontrol.pl` command for an action type (`MonitorAction::commandFor`).
pub fn zmcontrol_command(action_type: &str) -> Option<&'static str> {
    Some(match action_type {
        "LightOn" => "lightOn",
        "LightOff" => "lightOff",
        "IndicatorLightOn" => "indicatorLightOn",
        "IndicatorLightOff" => "indicatorLightOff",
        "AudioPlay" => "audioPlay",
        "AudioStop" => "audioStop",
        _ => return None,
    })
}

/// The crontab line for a scheduled action, or `None` when cron should not run
/// it (`MonitorAction::cronLine`). Every part is constrained, not quoted: the
/// schedule is validated, the command comes from a fixed list, ids are
/// integers.
pub fn action_line(a: &monitor_actions::Model, path_bin: &str) -> Option<String> {
    if a.trigger_on != "Schedule" || a.enabled == 0 {
        return None;
    }
    let schedule = canonical_schedule(&a.schedule)?;
    let command = zmcontrol_command(&a.action_type)?;
    if a.target_monitor_id == 0 {
        return None;
    }
    let mut line = format!(
        "{schedule} {path_bin}/zmcontrol.pl --id {}",
        a.target_monitor_id
    );
    if a.action_type == "AudioPlay" {
        if let Some(file) = a.audio_file {
            line.push_str(&format!(" --file={file}"));
        }
    }
    line.push_str(&format!(
        " --command={command} # ZoneMinder action {}",
        a.id
    ));
    Some(line)
}

/// The crontab line for a job, or `None` when it is not one to write
/// (`CronJob::cronLine`). Validated again here, not trusted from the row:
/// the crontab is the boundary, and a row may have been written by something
/// that did not check. Narrowing `ZM_ALLOWED_COMMANDS` drops jobs it no
/// longer covers at the next rebuild.
pub fn job_line(j: &cron_jobs::Model, allowed: &str) -> Option<String> {
    if j.enabled == 0 || !command_is_valid(&j.command) {
        return None;
    }
    let schedule = canonical_schedule(&j.schedule)?;
    if !command_is_allowed(&j.command, allowed) {
        warn!(
            "scheduled task {} is not in ZM_ALLOWED_COMMANDS, leaving it out of the crontab",
            j.id
        );
        return None;
    }
    Some(format!(
        "{schedule} {} # ZoneMinder job {}",
        j.command.trim(),
        j.id
    ))
}

// ---------------------------------------------------------------------------
// Installing the block
// ---------------------------------------------------------------------------

/// `ZM_ALLOWED_COMMANDS` from the Config table; empty (no restriction) when
/// unset, as on databases from before 1.39.57.
pub async fn allowed_commands(state: &AppState) -> String {
    crate::repo::config::get_config_value(state.db(), "ZM_ALLOWED_COMMANDS")
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// `Err(reason)` unless this process runs as ZoneMinder's web user.
fn runs_as_web_user() -> Result<(), String> {
    let conf = crate::configure::zmconf::ZmConfig::load();
    let Some(web_user) = conf.get("ZM_WEB_USER").filter(|u| !u.is_empty()) else {
        return Err("no ZM_WEB_USER in zm.conf, so the web user's crontab is unknown".into());
    };
    #[cfg(not(unix))]
    {
        let _ = web_user;
        Err("scheduled items use cron, which Windows doesn't have".to_string())
    }
    #[cfg(unix)]
    {
        let me = nix::unistd::User::from_uid(nix::unistd::Uid::effective())
            .ok()
            .flatten()
            .map(|u| u.name)
            .unwrap_or_default();
        if me == web_user {
            Ok(())
        } else {
            Err(format!(
                "zm-api runs as {me:?}, not ZoneMinder's web user {web_user:?}; writing this \
             account's crontab would run every scheduled item a second time"
            ))
        }
    }
}

/// The current crontab, `""` when there is none, `Err` when unreadable (and
/// then nothing may be written over it).
async fn read() -> Result<String, String> {
    let out = Command::new("crontab")
        .arg("-l")
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| format!("cannot run crontab -l: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout)
            .trim_end_matches('\n')
            .to_string());
    }
    let msg = stderr.trim();
    if out.status.code() == Some(1)
        && (msg.starts_with("no crontab for ") || msg.starts_with("crontab: no crontab for "))
    {
        return Ok(String::new());
    }
    Err(format!("crontab -l failed ({}): {msg}", out.status))
}

/// Install `content` as the crontab, through a pipe so it is never quoted.
async fn write(content: &str) -> Result<(), String> {
    let mut child = Command::new("crontab")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run crontab: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(content.as_bytes())
            .await
            .map_err(|e| format!("writing to crontab: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("crontab: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "crontab refused the block ({}): {} {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim(),
            String::from_utf8_lossy(&out.stdout).trim()
        ))
    }
}

/// Install `lines` as ZoneMinder's block in `existing`, through `write`.
/// Returns the lines installed and the ones left out.
///
/// `crontab` takes or refuses a file whole, so one line it won't have would
/// keep every other change out, whoever made it. When it refuses the block,
/// the lines go in one at a time and the refused ones stay out. The lines are
/// checked before they get here; this is for what those checks miss.
///
/// The first of those writes has none of our lines. If that is refused too,
/// the trouble is elsewhere (no `crontab`, an account cron won't serve, a bad
/// line of somebody else's) and the crontab is left as it was.
async fn install<F, Fut>(
    existing: &str,
    lines: Vec<String>,
    mut write: F,
) -> Result<(Vec<String>, Vec<String>), String>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let Err(why) = write(splice_block(existing, &lines)).await else {
        return Ok((lines, Vec::new()));
    };
    if lines.is_empty() || write(splice_block(existing, &[])).await.is_err() {
        return Err(why);
    }
    let (mut kept, mut refused) = (Vec::new(), Vec::new());
    for line in lines {
        kept.push(line);
        if let Err(e) = write(splice_block(existing, &kept)).await {
            let line = kept.pop().unwrap_or_default();
            error!("left out of the crontab, which refused it: {line:?}: {e}");
            refused.push(line);
        }
    }
    Ok((kept, refused))
}

/// Every line cron should run on this server, jobs first, as `cronRebuild`.
async fn lines(state: &AppState) -> Result<Vec<String>, sea_orm::DbErr> {
    let here = state.server_id;
    let allowed = allowed_commands(state).await;
    let mut out = Vec::new();
    let mut elsewhere = 0usize;

    let jobs = cron_jobs::Entity::find()
        .filter(cron_jobs::Column::Enabled.eq(1))
        .order_by_asc(cron_jobs::Column::Id)
        .all(state.db())
        .await?;
    for job in &jobs {
        // A job naming no server runs on every server.
        if matches!((job.server_id, here), (Some(s), Some(h)) if s != h) {
            elsewhere += 1;
            continue;
        }
        out.extend(job_line(job, &allowed));
    }

    let actions = monitor_actions::Entity::find()
        .filter(monitor_actions::Column::TriggerOn.eq("Schedule"))
        .filter(monitor_actions::Column::Enabled.eq(1))
        .order_by_asc(monitor_actions::Column::Id)
        .all(state.db())
        .await?;
    if !actions.is_empty() {
        let path_bin = crate::configure::zmconf::ZmConfig::load()
            .get("ZM_PATH_BIN")
            .filter(|p| !p.is_empty())
            .unwrap_or("/usr/bin")
            .trim_end_matches('/')
            .to_string();
        let live = |m: Option<&monitors::Model>| m.filter(|m| m.deleted == 0).cloned();
        for action in &actions {
            let Some(line) = action_line(action, &path_bin) else {
                continue;
            };
            let source = monitors::Entity::find_by_id(action.monitor_id)
                .one(state.db())
                .await?;
            let target = monitors::Entity::find_by_id(action.target_monitor_id)
                .one(state.db())
                .await?;
            // Nothing left for the line to drive.
            let (Some(_), Some(target)) = (live(source.as_ref()), live(target.as_ref())) else {
                continue;
            };
            // cron runs zmcontrol.pl here, so a target on another server would
            // be reached by nothing: left out and counted, as ZoneMinder does.
            if matches!((target.server_id, here), (Some(s), Some(h)) if s != 0 && s != h) {
                elsewhere += 1;
                continue;
            }
            out.push(line);
        }
    }
    if elsewhere > 0 {
        warn!("{elsewhere} scheduled item(s) belong to another server and were not written to this server's crontab");
    }
    Ok(out)
}

/// Regenerate ZoneMinder's block from `CronJobs` and the scheduled
/// `MonitorActions`. Called after every change to either (and when a monitor
/// is deleted); never fails the request that triggered it, but says what
/// happened.
pub async fn rebuild(state: &AppState) -> CrontabStatus {
    let status = |state, lines, message: Option<String>| CrontabStatus {
        state,
        lines,
        message,
    };
    // One at a time: each reads the crontab, changes it and writes it back.
    static REBUILDING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = REBUILDING.lock().await;
    if let Err(why) = runs_as_web_user() {
        warn!("not updating the crontab for scheduled items: {why}");
        return status(CrontabState::Skipped, Vec::new(), Some(why));
    }
    let lines = match lines(state).await {
        Ok(l) => l,
        Err(e) => {
            error!("reading scheduled items: {e}");
            return status(CrontabState::Failed, Vec::new(), Some(e.to_string()));
        }
    };
    let existing = match read().await {
        Ok(c) => c,
        Err(e) => {
            error!("{e}; not changing the crontab");
            return status(CrontabState::Failed, Vec::new(), Some(e));
        }
    };
    let (lines, refused) = match install(&existing, lines, |c| async move { write(&c).await }).await
    {
        Ok(done) => done,
        Err(e) => {
            error!("{e}");
            return status(CrontabState::Failed, Vec::new(), Some(e));
        }
    };
    debug!(
        "installed {} scheduled item(s) into the crontab",
        lines.len()
    );
    let message = (!refused.is_empty())
        .then(|| format!("crontab refused, and these are left out: {refused:?}"));
    status(CrontabState::Installed, lines, message)
}

#[cfg(test)]
mod tests {
    //! Cases from ZoneMinder's `tests/php/test_crontab.php` and
    //! `test_allowed_commands.php`, so the two implementations agree.
    use super::*;

    #[test]
    fn schedules_zoneminder_accepts() {
        for spec in [
            "* * * * *",
            "30 22 * * *",
            "0 8,12,18 * * *",
            "0 9 * * 1-5",
            "*/15 * * * *",
            "0-30/10 * * * *",
            "0 0 * * 0",
            "0 0 * * 7",
            "0 0 31 12 *",
            "0   22  *  *  *",
        ] {
            assert!(schedule_is_valid(spec), "{spec:?}");
        }
    }

    #[test]
    fn schedules_zoneminder_refuses() {
        let long = format!(
            "{} * * * *",
            (0..=30)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        for spec in [
            long.as_str(),
            "60 * * * *",
            "0 24 * * *",
            "0 0 0 * *",
            "0 0 1 13 *",
            "0 0 * * 8",
            "0 22-8 * * *",
            "*/0 * * * *",
            "5/10 * * * *",
            "1,2/5 * * * *",
            "30 22 * *",
            "30 22 * * * *",
            "",
            "hourly",
            "0 0 * * MON",
            "0,, * * * *",
            "1-2-3 * * * *",
            "* * * * *\n0 0 * * * rm -rf /",
            "* * * * *\r0 0 * * * id",
            "* * * * %",
            "* * * * *; id",
        ] {
            assert!(!schedule_is_valid(spec), "{spec:?}");
        }
    }

    #[test]
    fn commands() {
        for ok in [
            "/usr/local/bin/backup.sh",
            "/usr/bin/zmaudit.pl -f -d 2",
            "zmstats.pl | logger -t zm",
            "date +\\%F >> /tmp/zm.log",
        ] {
            assert!(command_is_valid(ok), "{ok:?}");
        }
        for bad in [
            "",
            "   ",
            "echo hi\n0 0 * * * rm -rf /",
            "echo hi\r0 0 * * * id",
            "date +%F",
            "echo 50% done",
            "echo \\\\%F",
            "echo hi \\",
        ] {
            assert!(!command_is_valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn programs() {
        assert_eq!(command_program("/bin/true"), Some("/bin/true"));
        assert_eq!(command_program("/bin/echo hello world"), Some("/bin/echo"));
        assert_eq!(command_program("\"/bin/my prog\""), Some("/bin/my prog"));
        assert_eq!(command_program("   "), None);
        assert_eq!(command_program("\"unterminated"), None);
    }

    #[test]
    fn allow_list() {
        let list = "/usr/local/bin/backup.sh";
        let cases = [
            ("/usr/local/bin/anything.sh", "", true),
            ("rm -rf /", "", true),
            ("anything; else", "   ", true),
            ("/usr/local/bin/backup.sh", list, true),
            (
                "/usr/bin/zmaudit.pl",
                "/usr/local/bin/backup.sh,/usr/bin/zmaudit.pl",
                true,
            ),
            ("/usr/bin/other", list, false),
            ("backup.sh", list, false),
            ("/usr/local/bin/backup.sh.evil", list, false),
            ("/usr/local/bin/backup.sh --full", list, true),
            (
                "/usr/local/bin/backup.sh /var/cache/zoneminder/events/1/2026-10-04/99",
                list,
                true,
            ),
            ("/usr/local/bin/backup.sh; rm -rf /", list, false),
            ("/usr/local/bin/backup.sh && rm -rf /", list, false),
            ("/usr/local/bin/backup.sh | mail attacker", list, false),
            ("/usr/local/bin/backup.sh `id`", list, false),
            ("/usr/local/bin/backup.sh $(id)", list, false),
            ("/usr/local/bin/backup.sh\ntouch /tmp/x", list, false),
            ("/usr/local/bin/backup.sh\r\ntouch /tmp/x", list, false),
            ("/usr/local/bin/backup.sh <(id)", list, false),
            ("/usr/local/bin/backup.sh >(id)", list, false),
        ];
        for (command, allowed, want) in cases {
            assert_eq!(
                command_is_allowed(command, allowed),
                want,
                "{command:?} / {allowed:?}"
            );
        }
    }

    fn ours() -> Vec<String> {
        vec!["30 22 * * * /usr/bin/zmcontrol.pl --id 24 --command lightOff".to_string()]
    }
    const THEIRS: &str =
        "# the admin's own entries\n0 3 * * * /usr/local/bin/backup.sh\n@reboot /usr/local/bin/warmup.sh\n";

    #[test]
    fn splicing_keeps_their_lines_and_is_idempotent() {
        let once = splice_block(THEIRS, &ours());
        assert!(once.contains("/usr/local/bin/backup.sh") && once.contains("@reboot"));
        assert!(once.contains("lightOff"));
        assert!(once.contains(BEGIN) && once.contains(END));
        let twice = splice_block(&once, &ours());
        assert_eq!(twice, once);
        assert_eq!(splice_block(&twice, &ours()), once);

        let changed = splice_block(
            &once,
            &["0 6 * * * /usr/bin/zmcontrol.pl --id 24 --command lightOn".to_string()],
        );
        assert!(!changed.contains("lightOff") && changed.contains("lightOn"));
        assert_eq!(changed.matches(BEGIN).count(), 1);

        let emptied = splice_block(&once, &[]);
        assert_eq!(emptied, THEIRS);
    }

    #[test]
    fn splicing_edge_cases() {
        assert_eq!(
            splice_block("", &ours()),
            format!("{BEGIN}\n{}\n{END}\n", ours()[0])
        );
        assert_eq!(splice_block("", &[]), "");
        assert!(splice_block(THEIRS, &ours()).ends_with('\n'));
        assert!(!splice_block("0 3 * * * /bin/true\r\n", &ours()).contains('\r'));

        let torn = format!("0 3 * * * /usr/local/bin/backup.sh\n{BEGIN}\n");
        let repaired = splice_block(&torn, &ours());
        assert!(repaired.contains("/usr/local/bin/backup.sh"));
        assert_eq!(repaired.matches(BEGIN).count(), 1);

        let sandwich =
            format!("0 1 * * * /bin/first\n{BEGIN}\nold line\n{END}\n0 2 * * * /bin/last\n");
        let resliced = splice_block(&sandwich, &ours());
        assert!(resliced.find("/bin/first") < resliced.find(BEGIN));
        assert!(resliced.find("/bin/last") > resliced.find(END));
        assert!(!resliced.contains("old line"));
    }

    fn action(trigger: &str, schedule: &str, action_type: &str) -> monitor_actions::Model {
        monitor_actions::Model {
            id: 7,
            monitor_id: 1,
            trigger_on: trigger.into(),
            schedule: schedule.into(),
            action_type: action_type.into(),
            target_monitor_id: 24,
            audio_file: Some(3),
            label: String::new(),
            enabled: 1,
            sequence: 0,
        }
    }

    #[test]
    fn action_lines() {
        assert_eq!(
            action_line(&action("Schedule", "30 22 * * *", "LightOff"), "/usr/bin").as_deref(),
            Some("30 22 * * * /usr/bin/zmcontrol.pl --id 24 --command=lightOff # ZoneMinder action 7")
        );
        assert_eq!(
            action_line(&action("Schedule", "0 7 * * 1-5", "AudioPlay"), "/opt/zm/bin").as_deref(),
            Some("0 7 * * 1-5 /opt/zm/bin/zmcontrol.pl --id 24 --file=3 --command=audioPlay # ZoneMinder action 7")
        );
        assert_eq!(
            action_line(&action("Alarm", "30 22 * * *", "LightOff"), "/usr/bin"),
            None
        );
        assert_eq!(
            action_line(&action("Schedule", "nonsense", "LightOff"), "/usr/bin"),
            None
        );
        let mut off = action("Schedule", "30 22 * * *", "LightOff");
        off.enabled = 0;
        assert_eq!(action_line(&off, "/usr/bin"), None);
    }

    #[test]
    fn job_lines() {
        let job = |command: &str| cron_jobs::Model {
            id: 4,
            name: "backup".into(),
            enabled: 1,
            schedule: "0 3 * * *".into(),
            command: command.into(),
            server_id: None,
        };
        assert_eq!(
            job_line(&job("/usr/local/bin/backup.sh --full"), "").as_deref(),
            Some("0 3 * * * /usr/local/bin/backup.sh --full # ZoneMinder job 4")
        );
        assert_eq!(job_line(&job("date +%F"), ""), None);
        assert_eq!(
            job_line(&job("/usr/bin/other"), "/usr/local/bin/backup.sh"),
            None
        );
        assert!(job_line(&job("/usr/local/bin/backup.sh"), "/usr/local/bin/backup.sh").is_some());
    }

    /// cron separates fields with space and tab only. Anything else Unicode
    /// calls white space would sit inside a field, and `crontab` refuses the
    /// whole file for one bad field.
    #[test]
    fn a_schedule_holds_nothing_but_cron_characters() {
        for spec in [
            "0\u{b}0 * * *",
            "0\u{c}0 * * *",
            "0\u{a0}0 * * *",
            "0 0 *\u{2028}* *",
            "0 0 * *\u{85}*",
            "0 0 * * *\u{3000}",
            // Digits, but not ASCII ones.
            "\u{663} 0 * * *",
            "0 0 * * * #",
            "0 0 * * * x",
            "0 0 * * \\*",
        ] {
            assert!(!schedule_is_valid(spec), "{spec:?}");
            assert_eq!(canonical_schedule(spec), None, "{spec:?}");
        }
    }

    #[test]
    fn a_canonical_schedule_is_five_fields_with_one_space_between() {
        assert_eq!(
            canonical_schedule("0 22 * * *").as_deref(),
            Some("0 22 * * *")
        );
        assert_eq!(
            canonical_schedule(" 0\t22  *\t\t* 1-5 ").as_deref(),
            Some("0 22 * * 1-5")
        );
        assert_eq!(canonical_schedule("30 22 * *"), None);
    }

    /// The line is built from the parsed fields, not from the stored text.
    #[test]
    fn lines_carry_the_canonical_schedule() {
        let line = action_line(&action("Schedule", "30\t22  * * *", "LightOff"), "/usr/bin");
        assert_eq!(
            line.as_deref(),
            Some("30 22 * * * /usr/bin/zmcontrol.pl --id 24 --command=lightOff # ZoneMinder action 7")
        );
        let job = cron_jobs::Model {
            id: 4,
            name: "backup".into(),
            enabled: 1,
            schedule: "0\t3 *  * *".into(),
            command: "/bin/true".into(),
            server_id: None,
        };
        assert_eq!(
            job_line(&job, "").as_deref(),
            Some("0 3 * * * /bin/true # ZoneMinder job 4")
        );
    }

    /// A `crontab` that refuses any content holding "BAD", and what it has
    /// installed.
    #[allow(clippy::type_complexity)]
    fn picky() -> (
        std::sync::Arc<std::sync::Mutex<String>>,
        impl FnMut(String) -> std::future::Ready<Result<(), String>>,
    ) {
        let installed = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen = installed.clone();
        let write = move |content: String| {
            std::future::ready(if content.contains("BAD") {
                Err("bad minute".to_string())
            } else {
                *seen.lock().unwrap() = content;
                Ok(())
            })
        };
        (installed, write)
    }

    fn line(n: u32, command: &str) -> String {
        format!("0 {n} * * * {command} # ZoneMinder job {n}")
    }

    /// One line `crontab` won't take costs that line, not everybody's.
    #[tokio::test]
    async fn a_refused_line_is_left_out_and_the_rest_installed() {
        const THEIRS: &str = "0 3 * * * /usr/local/bin/backup.sh\n";
        let lines = vec![line(1, "/bin/a"), line(2, "BAD"), line(3, "/bin/c")];
        let (installed, write) = picky();
        let (kept, dropped) = install(THEIRS, lines.clone(), write).await.unwrap();
        assert_eq!(kept, vec![lines[0].clone(), lines[2].clone()]);
        assert_eq!(dropped, vec![lines[1].clone()]);
        let now = installed.lock().unwrap().clone();
        assert_eq!(now, splice_block(THEIRS, &kept));
        assert!(now.contains("/usr/local/bin/backup.sh"));
    }

    #[tokio::test]
    async fn a_block_crontab_accepts_is_installed_in_one_go() {
        let lines = vec![line(1, "/bin/a"), line(2, "/bin/b")];
        let (installed, mut write) = picky();
        let mut calls = 0;
        let counted = |content: String| {
            calls += 1;
            write(content)
        };
        let (kept, dropped) = install("", lines.clone(), counted).await.unwrap();
        assert_eq!((kept, dropped), (lines.clone(), Vec::new()));
        assert_eq!(calls, 1);
        assert_eq!(*installed.lock().unwrap(), splice_block("", &lines));
    }

    /// When the lines outside the block are what `crontab` refuses, nothing of
    /// ours can be installed and nothing is changed.
    #[tokio::test]
    async fn a_crontab_refused_without_our_lines_is_left_alone() {
        let (installed, write) = picky();
        let err = install("BAD line of theirs\n", vec![line(1, "/bin/a")], write)
            .await
            .unwrap_err();
        assert!(err.contains("bad minute"), "{err}");
        assert_eq!(*installed.lock().unwrap(), "");
    }
}
