//! Reading the account files: whole files, line by line, whatever their length. `core` only, so
//! userland/session-tests runs its tests on the host.

/// Hand every line of a file (without its newline) to `f` until that returns false. `read` fills
/// the slice and returns the number of bytes, 0 at the end, negative on an error. A line that does
/// not fit into `buf` is left out as a whole. False: the file could not be read to its end.
pub fn each_line(buf: &mut [u8], mut read: impl FnMut(&mut [u8]) -> isize, mut f: impl FnMut(&[u8]) -> bool) -> bool {
    let mut have = 0;
    let mut skipping = false;
    loop {
        if have == buf.len() {
            skipping = true;
            have = 0;
        }
        let n = read(&mut buf[have..]);
        if n < 0 {
            return false;
        }
        if n == 0 {
            if have > 0 && !skipping {
                f(&buf[..have]);
            }
            return true;
        }
        let end = have + n as usize;
        let mut start = 0;
        while let Some(i) = buf[start..end].iter().position(|&b| b == b'\n') {
            if skipping {
                skipping = false;
            } else if !f(&buf[start..start + i]) {
                return true;
            }
            start += i + 1;
        }
        buf.copy_within(start..end, 0);
        have = end - start;
    }
}

/// The fields of `line` when it is a complete record of `user` with at least `N` fields.
fn record<'a, const N: usize>(line: &'a [u8], user: &str) -> Option<[&'a str; N]> {
    let mut it = core::str::from_utf8(line).ok()?.splitn(N, ':');
    let mut out = [""; N];
    for o in out.iter_mut() {
        *o = it.next()?;
    }
    (!user.is_empty() && out[0] == user).then_some(out)
}

/// name, password, uid, gid, gecos, home, shell of `user`'s /etc/passwd line.
pub fn passwd_record<'a>(line: &'a [u8], user: &str) -> Option<[&'a str; 7]> {
    record::<7>(line, user)
}

/// The password field of `user`'s /etc/shadow line. A line that ends inside or right after that
/// field is damaged and gives `None`: the account is locked, not without a password.
pub fn shadow_field<'a>(line: &'a [u8], user: &str) -> Option<&'a str> {
    record::<3>(line, user).map(|r| r[1])
}

/// Is this the password an image is published with (root/root, leandro/leandro)? sshd refuses the same ones.
pub fn is_published_password(user: &str, password: &[u8]) -> bool {
    !user.is_empty() && user.as_bytes() == password
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(data: &[u8], buf: usize, step: usize) -> Vec<Vec<u8>> {
        let (mut b, mut at, mut out) = (vec![0u8; buf], 0, Vec::new());
        assert!(each_line(
            &mut b,
            |d| {
                let n = d.len().min(step).min(data.len() - at);
                d[..n].copy_from_slice(&data[at..at + n]);
                at += n;
                n as isize
            },
            |l| {
                out.push(l.to_vec());
                true
            },
        ));
        out
    }

    #[test]
    fn long_files_are_read_whole() {
        let mut text = String::new();
        for i in 0..2000 {
            text += &format!("user{i}:$6$salt$hash{i}:20000:0:99999:7:::\n");
        }
        for step in [1, 7, 4096, 1 << 20] {
            let l = lines(text.as_bytes(), 256, step);
            assert_eq!(l.len(), 2000, "step {step}");
            assert_eq!(shadow_field(&l[1999], "user1999"), Some("$6$salt$hash1999"));
        }
    }

    #[test]
    fn a_line_that_does_not_fit_is_left_out() {
        let text = [&b"a:1\n"[..], &[b'x'; 100], b"\nb:2\nc:3"].concat();
        assert_eq!(lines(&text, 32, 5), [b"a:1".to_vec(), b"b:2".to_vec(), b"c:3".to_vec()]);
    }

    #[test]
    fn a_damaged_shadow_line_is_no_empty_password() {
        for l in ["bob", "bob:", "bob:$6$x$y"] {
            assert_eq!(shadow_field(l.as_bytes(), "bob"), None, "{l}");
        }
        assert_eq!(shadow_field(b"bob::20000:0:99999:7:::", "bob"), Some(""));
        assert_eq!(shadow_field(b"bob:!:20000", "bob"), Some("!"));
        assert_eq!(shadow_field(b"bobby:x:1", "bob"), None);
        assert_eq!(shadow_field(b":x:1", ""), None);
    }

    #[test]
    fn the_published_password_is_the_user_name() {
        assert!(is_published_password("leandro", b"leandro"));
        assert!(!is_published_password("leandro", b"Leandro"));
        assert!(!is_published_password("leandro", b"root"));
        assert!(!is_published_password("", b""));
    }

    #[test]
    fn passwd_lines_need_all_fields() {
        assert_eq!(passwd_record(b"bob:x:1:2:B:/home/bob:/bin/sh", "bob").unwrap()[6], "/bin/sh");
        assert!(passwd_record(b"bob:x:1:2:B:/home/bob", "bob").is_none());
    }

    #[test]
    fn a_read_error_is_reported() {
        assert!(!each_line(&mut [0; 16], |_| -1, |_| true));
    }
}
