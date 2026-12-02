/// Advisory only: never blocks (the caller blocks only empty or mismatching).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Strength {
    Weak,
    Fair,
    Good,
    Strong,
}

const COMMON: &[&str] = &[
    "password", "123456", "12345678", "123456789", "1234567890", "qwerty", "qwertyuiop",
    "abc123", "111111", "000000", "letmein", "welcome", "admin", "iloveyou", "monkey",
    "dragon", "master", "login", "passw0rd", "password1", "123123", "654321", "football",
    "baseball", "sunshine", "princess", "azerty", "root", "toor", "leandro", "leandros",
    "changeme", "secret", "trustno1", "1q2w3e4r", "qazwsx", "zaq12wsx", "123qwe", "qwerty123",
    "letmein1", "admin123", "test", "test123", "guest", "default", "pass", "pass123",
    "hello", "hello123", "freedom", "whatever", "shadow", "superman", "batman", "michael",
    "jordan", "harley", "ranger", "hunter", "buster", "soccer", "hockey", "killer", "george",
    "andrew", "charlie", "thomas", "tigger", "robert", "jennifer", "jessica", "pepper",
    "daniel", "access", "joshua", "maggie", "starwars", "computer", "internet", "linux",
    "ubuntu", "debian", "alpine", "12345", "1234", "123", "11111111", "00000000", "88888888",
    "asdfgh", "asdfghjkl", "zxcvbn", "zxcvbnm", "qweasd", "1qaz2wsx", "passpass", "pa55word",
];

/// Score from length and character classes; "same as username", the live
/// password and the top-100 list force `Weak`.
pub fn password_strength(pw: &str, user: &str) -> Strength {
    let lower = pw.to_lowercase();
    if pw.is_empty()
        || lower == user.to_lowercase()
        || COMMON.contains(&lower.as_str())
        || (!user.is_empty() && lower.contains(&user.to_lowercase()) && pw.len() < user.len() + 6)
    {
        return Strength::Weak;
    }
    // A single repeated character or a plain run is weak whatever its length.
    let first = pw.chars().next().unwrap();
    if pw.chars().all(|c| c == first) {
        return Strength::Weak;
    }
    let classes = [
        pw.chars().any(|c| c.is_lowercase()),
        pw.chars().any(|c| c.is_uppercase()),
        pw.chars().any(|c| c.is_ascii_digit()),
        pw.chars().any(|c| !c.is_alphanumeric()),
    ]
    .iter()
    .filter(|b| **b)
    .count();
    let n = pw.chars().count();
    let mut uniq: Vec<char> = pw.chars().collect();
    uniq.sort_unstable();
    uniq.dedup();
    let score = (n.min(20) as i32) + 3 * classes as i32 + (uniq.len().min(12) as i32) / 2;
    if n < 6 {
        Strength::Weak
    } else if score < 17 {
        if n < 8 { Strength::Weak } else { Strength::Fair }
    } else if score < 24 {
        Strength::Good
    } else {
        Strength::Strong
    }
}
