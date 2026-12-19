//! The shell's commands for labels and grants (the taint and grants
//! milestone): the shell is the trusted console, where the user speaks
//! for themself.
//!
//! - `grant APP LABEL HOST [once]` releases data labeled LABEL to HOST for
//!   the instance APP, for the session or once; `revoke ID` takes a grant
//!   back; `grants` lists them, and the folders granted to apps.
//! - `audit` shows the kernel's audit log: every release and refusal.
//! - `taint APP` shows the labels an instance holds.
//! - `labels PATH` shows a file's or folder's labels, and `label PATH
//!   LABEL` adds one (labels are never taken away).
//! - `grant-folder APP PATH` grants a folder of the user's zone to an app,
//!   which it gets by name from then on, and `revoke-folder APP NAME`
//!   takes it back.

use crate::squire::storage::files::Folder;
use crate::squire::storage::zones;
use crate::squire::taint::grants::{self, Duration, Entry};

/// `grant`'s lines.
pub fn grant(args: &[&str]) -> Result<Vec<String>, String> {
    let (app, label, host, duration) = match *args {
        [app, label, host] => (app, label, host, Duration::Session),
        [app, label, host, "once"] => (app, label, host, Duration::Once),
        _ => return Err("grant takes an app, a label, a host, and once if only once".into()),
    };
    let id = grants::give(app, label, host, duration)?;
    let how = match duration {
        Duration::Once => "once",
        Duration::Session => "until restart",
    };
    Ok(vec![format!(
        "grant {id}: {app} may send data labeled {label} to {host}, {how}"
    )])
}

/// `revoke`'s lines.
pub fn revoke(args: &[&str]) -> Result<Vec<String>, String> {
    let [id] = args else {
        return Err("revoke takes a grant's number".into());
    };
    let id: u32 = id.parse().map_err(|_| format!("not a grant's number: {id}"))?;
    grants::revoke(id)?;
    Ok(vec![format!("revoked grant {id}")])
}

/// `grants`'s lines.
pub fn list() -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    for g in grants::current() {
        let how = match g.duration {
            Duration::Once => "once",
            Duration::Session => "until restart",
        };
        lines.push(format!(
            "{:>3}  {} may send {} to {}, {how}",
            g.id, g.app, g.label, g.host
        ));
    }
    for (app, path) in zones::folder_grants()? {
        lines.push(format!("     {app} has the folder {path}"));
    }
    if lines.is_empty() {
        lines.push("no grants".into());
    }
    Ok(lines)
}

/// `audit`'s lines.
pub fn audit() -> Vec<String> {
    let entries = grants::audit();
    if entries.is_empty() {
        return vec!["nothing labeled went anywhere".into()];
    }
    entries.iter().map(audit_line).collect()
}

fn audit_line(e: &Entry) -> String {
    let what = match e.released {
        true => "released",
        false => "refused",
    };
    format!(
        "{}  {what}: {} to {} for {}",
        date_time(e.time),
        e.labels.join(", "),
        e.host,
        e.app
    )
}

/// `taint`'s lines.
pub fn taint(args: &[&str]) -> Result<Vec<String>, String> {
    let [app] = args else {
        return Err("taint takes an instance's name".into());
    };
    let (labels, trusted) = grants::labels(app)?;
    Ok(vec![match (trusted, labels.is_empty()) {
        (true, _) => format!("{app} is trusted with labeled data, and holds none"),
        (false, true) => format!("{app} holds no labeled data"),
        (false, false) => format!("{app} holds data labeled {}", labels.join(", ")),
    }])
}

/// `labels`'s lines, for a path in `here`.
pub fn labels(here: &Folder, args: &[&str]) -> Result<Vec<String>, String> {
    let [path] = args else {
        return Err("labels takes a path".into());
    };
    let labels = match here.open_folder(path) {
        Ok(folder) => folder.labels()?,
        Err(_) => here.open_file(path, false)?.labels()?,
    };
    Ok(vec![match labels.is_empty() {
        true => format!("{path}: no labels"),
        false => format!("{path}: {}", labels.join(", ")),
    }])
}

/// `label`'s lines, for a path in `here`.
pub fn label(here: &Folder, args: &[&str]) -> Result<Vec<String>, String> {
    let [path, label] = args else {
        return Err("label takes a path and a label".into());
    };
    match here.open_folder(path) {
        Ok(folder) => folder.add_label(label)?,
        Err(_) => here.open_file(path, false)?.add_label(label)?,
    }
    Ok(vec![format!("{path} is labeled {label}")])
}

/// `grant-folder`'s lines, for a path in the user's zone.
pub fn grant_folder(args: &[&str]) -> Result<Vec<String>, String> {
    let [app, path] = args else {
        return Err("grant-folder takes an app and a path in the user's zone".into());
    };
    zones::grant_folder(app, path)?;
    Ok(vec![format!("{app} has the folder {path}")])
}

/// `revoke-folder`'s lines.
pub fn revoke_folder(args: &[&str]) -> Result<Vec<String>, String> {
    let [app, name] = args else {
        return Err("revoke-folder takes an app and a folder's name".into());
    };
    zones::revoke_folder(app, name)?;
    Ok(vec![format!("{app} no longer has the folder {name}")])
}

/// `time` (seconds since 1970, UTC) as `2026-12-19 05:40:03`.
pub fn date_time(time: u64) -> String {
    let days = time / 86_400;
    let seconds = time % 86_400;
    // Howard Hinnant's days-to-civil, for days since 1970-01-01.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_dates_in_utc() {
        assert_eq!(date_time(0), "1970-01-01 00:00:00");
        assert_eq!(date_time(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(date_time(1_797_658_803), "2026-12-19 05:40:03");
    }

    #[test]
    fn audit_lines_say_what_went_where() {
        let entry = Entry {
            time: 0,
            app: "contacts".into(),
            labels: vec!["user:contacts".into()],
            host: "squire.test".into(),
            released: false,
        };
        assert_eq!(
            audit_line(&entry),
            "1970-01-01 00:00:00  refused: user:contacts to squire.test for contacts"
        );
    }
}
