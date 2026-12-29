//! What apk's output and database say about a change that has ended. No dependencies: ports/sysbus-tests includes this
//! file verbatim.

/// apk's error lines, then the end of its output: the end alone may only say "1 error". A warning counts too: a file or a
/// directory whose owner or mode could not be set is only a warning in apk's text, but one of its errors. Warnings never
/// push an error out.
/// `broken`: the packages marked as broken, named when the text has no reason (apk counts them again in every change).
pub fn failure_lines(out: &str, broken: &[String]) -> String {
    let lines: Vec<&str> = out.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    let end = lines.len().saturating_sub(3);
    let error = |l: &str| l.starts_with("ERROR") || l.contains("error:");
    let named = |l: &&str| error(l) || l.starts_with("WARNING");
    let (mut errors, mut warnings) = (10u32, 3u32);
    let mut msg: Vec<&str> = lines[..end]
        .iter()
        .copied()
        .filter(|l| {
            let left = if error(l) { &mut errors } else if named(l) { &mut warnings } else { return false };
            let take = *left > 0;
            *left = left.saturating_sub(1);
            take
        })
        .collect();
    msg.extend(&lines[end..]);
    let mut msg = msg.join("; ");
    if !broken.is_empty() && !lines.iter().any(named) {
        msg.push_str("; broken by an earlier change: ");
        msg.push_str(&broken.join(" "));
    }
    msg
}

/// The packages that apk's database marks as broken: a file (f) or a script (s) failed.
pub fn broken_packages(db: &str) -> Vec<String> {
    let mut v = Vec::new();
    let mut name = "";
    for l in db.lines() {
        if let Some(n) = l.strip_prefix("P:") {
            name = n;
        } else if l.strip_prefix("f:").is_some_and(|f| f.contains(['f', 's'])) {
            v.push(name.to_string());
        }
    }
    v
}

/// apk's closing line, "2 errors; 9 MiB in 3 packages": how many it counted.
fn error_count(out: &str) -> Option<usize> {
    out.lines().rev().find_map(|l| {
        let (n, rest) = l.trim().split_once(' ')?;
        rest.starts_with("error").then(|| n.parse().ok()).flatten()
    })
}

fn has_package(db: &str, name: &str) -> bool {
    db.lines().any(|l| match l.split_at_checked(2) {
        Some(("P:", n)) => n == name,
        Some(("p:", all)) => all.split(' ').any(|p| p.split('=').next() == Some(name)),
        _ => false,
    })
}

/// apk fails every change while a package stays broken, also a change that did all it was asked to. `before` and `after`
/// are the database around the change. Some(the broken packages) if apk counted nothing but those: they were broken
/// before, apk named no error, its count is not higher than theirs, and the database shows the change.
pub fn done_despite_broken(verb: &str, names: &[String], out: &str, before: &str, after: &str) -> Option<Vec<String>> {
    let (old, new) = (broken_packages(before), broken_packages(after));
    let errors = error_count(out)?;
    let named_error = out.lines().any(|l| l.trim_start().starts_with("ERROR") || l.contains("error:"));
    if named_error || errors == 0 || errors > new.len() || !new.iter().all(|p| old.contains(p)) || names.iter().any(|n| new.contains(n)) {
        return None;
    }
    let shown = match verb {
        "add" => names.iter().all(|n| has_package(after, n)),
        "del" => !names.iter().any(|n| after.lines().any(|l| l.strip_prefix("P:") == Some(n.as_str()))),
        "upgrade" => true,
        _ => false,
    };
    shown.then_some(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reason_of_a_failure_is_in_the_message() {
        let end = "Executing a-1.post-install\nExecuting b-1.trigger\n1 error; 9 MiB in 3 packages\n";
        let text = |l: &str| format!("(1/1) Installing htop (3.5.3-r0)\n{l}\n{end}");
        let short = "Executing a-1.post-install; Executing b-1.trigger; 1 error; 9 MiB in 3 packages";
        for l in ["WARNING: failed to update directory usr/bin: owner", "ERROR: a-1.post-install: exited with error 1"] {
            assert_eq!(failure_lines(&text(l), &["b".into()]), format!("{l}; {short}"));
        }
        assert_eq!(failure_lines(&text(""), &[]), short);
        assert_eq!(failure_lines(&text(""), &["b".into()]), format!("{short}; broken by an earlier change: b"));
    }

    #[test]
    fn warnings_do_not_push_an_error_out_of_the_message() {
        let out = "WARNING: a\nWARNING: b\nWARNING: c\nWARNING: d\nERROR: htop-1.post-install: script exited with error 1\nx\ny\nz\n";
        assert_eq!(failure_lines(out, &[]), "WARNING: a; WARNING: b; WARNING: c; ERROR: htop-1.post-install: script exited with error 1; x; y; z");
    }

    #[test]
    fn broken_packages_are_those_with_a_failed_file_or_script() {
        assert_eq!(broken_packages("P:a\nf:S\n\nP:b\nf:fS\n\nP:c\nf:s\n\nP:d\nf:x\n\nP:e\nF:usr\n"), ["b", "c"]);
    }

    #[test]
    fn a_change_that_apk_fails_only_for_an_older_broken_package_is_done() {
        let db = |x: &str| format!("P:b\nf:s\n\n{x}");
        let had = db("P:htop\np:cmd:htop=3\n\n");
        let none = db("");
        let end = |l: &str| format!("(1/1) Installing htop (3.5.3-r0)\n{l}\n1 error; 9 MiB in 3 packages\n");
        let n = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let done = |verb, out: &str, before: &str, after: &str| done_despite_broken(verb, &n(&["htop"]), out, before, after);
        assert_eq!(done("add", &end(""), &none, &had), Some(n(&["b"])));
        assert_eq!(done("del", &end(""), &had, &none), Some(n(&["b"])));
        assert_eq!(done("upgrade", &end(""), &had, &had), Some(n(&["b"])));
        // the change is not in the database
        assert_eq!(done("add", &end(""), &none, &none), None);
        assert_eq!(done("del", &end(""), &had, &had), None);
        // an error apk names, or counts beyond the broken packages
        assert_eq!(done("add", &end("ERROR: htop-3.5.3-r0: IO ERROR"), &none, &had), None);
        assert_eq!(done("add", "2 errors; 9 MiB in 3 packages\n", &none, &had), None);
        // broken by this change, or nothing broken before, or apk did not get to its end
        assert_eq!(done("add", &end(""), &none, &db("P:htop\nf:s\n\n")), None);
        assert_eq!(done("add", &end(""), "", &had), None);
        assert_eq!(done("add", "another change is running\n", &none, &had), None);
        assert_eq!(done("update", &end(""), &had, &had), None);
    }
}
