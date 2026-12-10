//! Rules for possible secrets: file names that usually hold one, and tokens
//! with a distinctive prefix. Pure: text in, masked findings out.

use std::path::Path;
use std::sync::LazyLock;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use regex::{Regex, RegexSet};
use sha2::{Digest, Sha256};

/// A line holding either marker is never reported.
const ALLOW_MARKERS: [&str; 2] = ["gitst:allow", "gitleaks:allow"];

/// `(id, label, pattern)`. Only tokens with a distinctive prefix: entropy
/// and keyword rules mostly find placeholders.
const CONTENT_RULES: &[(&str, &str, &str)] = &[
    (
        "private-key",
        "private key",
        r"-----BEGIN [A-Z ]*PRIVATE KEY( BLOCK)?-----",
    ),
    (
        "aws-access-key",
        "AWS access key",
        r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
    ),
    (
        "github-token",
        "GitHub token",
        r"\b(?:gh[pousr]_[A-Za-z0-9]{36}|github_pat_[A-Za-z0-9_]{82})\b",
    ),
    (
        "gitlab-token",
        "GitLab token",
        r"\bglpat-[A-Za-z0-9_-]{20,}",
    ),
    (
        "slack-token",
        "Slack token",
        r"\bxox[baprs]-[A-Za-z0-9-]{10,}",
    ),
    (
        "slack-webhook",
        "Slack webhook",
        r"hooks\.slack\.com/services/T[A-Za-z0-9_]+/B[A-Za-z0-9_]+/[A-Za-z0-9_]+",
    ),
    (
        "stripe-live-key",
        "Stripe live key",
        r"\b(?:sk|rk)_live_[A-Za-z0-9]{24,}",
    ),
    (
        "google-api-key",
        "Google API key",
        r"\bAIza[0-9A-Za-z_-]{35}\b",
    ),
    (
        "anthropic-key",
        "Anthropic key",
        r"\bsk-ant-[A-Za-z0-9_-]{32,}",
    ),
    (
        "openai-key",
        "OpenAI key",
        r"\bsk-(?:proj|svcacct|admin)-[A-Za-z0-9_-]{20,}",
    ),
    ("npm-token", "npm token", r"\bnpm_[A-Za-z0-9]{36}\b"),
    (
        "sendgrid-key",
        "SendGrid key",
        r"\bSG\.[A-Za-z0-9_-]{22}\.[A-Za-z0-9_-]{43}\b",
    ),
];

/// Suffixes that mark an `.env` file as a template.
const ENV_TEMPLATES: [&str; 5] = [".example", ".sample", ".template", ".dist", ".defaults"];
const SSH_KEYS: [&str; 4] = ["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519"];
/// Binary key stores, whose contents cannot be scanned.
const KEY_STORES: [&str; 5] = ["p12", "pfx", "jks", "keystore", "kdbx"];
const CREDENTIAL_FILES: [&str; 4] = [".git-credentials", ".netrc", ".pgpass", ".htpasswd"];
/// Longest masked snippet, in characters.
const MASK_MAX: usize = 24;

struct Compiled {
    /// Which rules match a line, in one pass.
    set: RegexSet,
    /// Each rule alone, to find what it matched.
    each: Vec<Regex>,
}

static COMPILED: LazyLock<Compiled> = LazyLock::new(|| Compiled {
    set: RegexSet::new(CONTENT_RULES.iter().map(|r| r.2)).expect("leak rules compile"),
    each: CONTENT_RULES
        .iter()
        .map(|r| Regex::new(r.2).expect("leak rule compiles"))
        .collect(),
});

/// A content rule's match on one line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub rule: &'static str,
    pub label: &'static str,
    pub line: u32,
    /// Masked.
    pub snippet: String,
    /// SHA-256 of the matched text, as lowercase hex. `None` for a private
    /// key, whose match is only the header every key of its type shares:
    /// such a finding is marked by its path.
    pub fingerprint: Option<String>,
}

/// Content rules over `(line number, text)` pairs: at most one hit per rule
/// per line. Lines with an allow marker are skipped, and so are matches
/// containing `EXAMPLE`, as in documentation keys.
pub fn scan_lines<'a>(lines: impl IntoIterator<Item = (u32, &'a str)>) -> Vec<Hit> {
    let c = &*COMPILED;
    let mut hits = Vec::new();
    for (line, text) in lines {
        if ALLOW_MARKERS.iter().any(|m| text.contains(m)) {
            continue;
        }
        for i in c.set.matches(text).iter() {
            let Some(m) = c.each[i].find(text) else {
                continue;
            };
            if m.as_str().contains("EXAMPLE") {
                continue;
            }
            let (rule, label, _) = CONTENT_RULES[i];
            hits.push(Hit {
                rule,
                label,
                line,
                snippet: mask(rule, m.as_str()),
                fingerprint: (rule != "private-key").then(|| fingerprint(m.as_str())),
            });
        }
    }
    hits
}

/// The filename rule a repo-relative path matches, as `(id, label)`.
pub fn check_path(path: &str) -> Option<(&'static str, &'static str)> {
    let path = path.trim_end_matches('/').to_ascii_lowercase();
    let name = path.rsplit('/').next().unwrap_or(&path);
    let is_env = name == ".env"
        || (name.starts_with(".env.") && !ENV_TEMPLATES.iter().any(|s| name.ends_with(s)));
    let is_key_store = name
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && KEY_STORES.contains(&ext));
    if is_env {
        Some(("env-file", ".env file"))
    } else if SSH_KEYS.contains(&name) {
        Some(("ssh-private-key", "SSH private key"))
    } else if is_key_store {
        Some(("key-store", "key store"))
    } else if CREDENTIAL_FILES.contains(&name)
        || path == ".aws/credentials"
        || path.ends_with("/.aws/credentials")
    {
        Some(("credentials-file", "credentials file"))
    } else if name == "terraform.tfstate" || name.starts_with("terraform.tfstate.") {
        Some(("terraform-state", "Terraform state"))
    } else {
        None
    }
}

/// The SHA-256 of a matched token, as 64 lowercase hex digits: names a
/// value without holding it.
pub fn fingerprint(matched: &str) -> String {
    format!("{:x}", Sha256::digest(matched.as_bytes()))
}

/// The first and last four characters with `•` between, at most
/// `MASK_MAX` long; a short match keeps only its first four. A private-key
/// header is not secret and is kept whole.
pub fn mask(rule: &str, matched: &str) -> String {
    if rule == "private-key" {
        return matched.to_string();
    }
    let chars: Vec<char> = matched.chars().collect();
    let n = chars.len();
    let head: String = chars.iter().take(4).collect();
    if n < 12 {
        return format!("{head}•••");
    }
    let tail: String = chars[n - 4..].iter().collect();
    let dots = (n - 8).min(MASK_MAX - 8);
    format!("{head}{}{tail}", "•".repeat(dots))
}

/// Whether `pattern` is a valid `leak_allow` entry (gitignore syntax).
pub fn valid_allow_pattern(pattern: &str) -> bool {
    GitignoreBuilder::new("").add_line(None, pattern).is_ok()
}

/// A `leak_allow` entry, as a quoted TOML string, that covers exactly the
/// repo-relative `path`: anchored with `/`, and with the characters that
/// are special in `.gitignore` syntax put in a class of their own, which
/// works whether or not backslash escapes do (they don't on Windows).
pub fn allow_entry(path: &str) -> String {
    // Trailing spaces are dropped unless quoted.
    let body = path.trim_end_matches(' ');
    let mut pattern = String::from("/");
    for c in body.chars() {
        match c {
            '*' | '?' | '[' | '{' | '}' | '\\' => {
                pattern.push('[');
                pattern.push(c);
                pattern.push(']');
            }
            _ => pattern.push(c),
        }
    }
    for _ in body.len()..path.len() {
        pattern.push_str("[ ]");
    }
    toml::Value::String(pattern).to_string()
}

/// `leak_allow` as a matcher rooted at the repository. Invalid patterns are
/// skipped: the config warning has already named them.
pub fn allow_matcher(root: &Path, patterns: &[String]) -> Gitignore {
    let mut b = GitignoreBuilder::new(root);
    for p in patterns {
        let _ = b.add_line(None, p);
    }
    b.build().unwrap_or_else(|_| Gitignore::empty())
}

/// Whether a repo-relative path is covered by `leak_allow`.
pub fn is_allowed(allow: &Gitignore, path: &str) -> bool {
    allow.matched_path_or_any_parents(path, false).is_ignore()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fake secrets are assembled at run time so this file holds nothing a
    // scanner — GitHub's, or gitst watching its own repository — would flag.
    fn aws() -> String {
        format!("{}{}", "AK", "IAQ7LM2XRT5VBN8KWD")
    }

    fn rules(line: &str) -> Vec<&'static str> {
        scan_lines([(1, line)])
            .into_iter()
            .map(|h| h.rule)
            .collect()
    }

    #[test]
    fn each_content_rule_matches_a_realistic_token() {
        let cases: Vec<(&str, String)> = vec![
            (
                "private-key",
                format!("-----BEGIN RSA {}-----", "PRIVATE KEY"),
            ),
            ("private-key", format!("-----BEGIN {}-----", "PRIVATE KEY")),
            (
                "private-key",
                format!("-----BEGIN OPENSSH {}-----", "PRIVATE KEY"),
            ),
            (
                "private-key",
                format!("-----BEGIN PGP {} BLOCK-----", "PRIVATE KEY"),
            ),
            ("aws-access-key", format!("aws_access_key_id = {}", aws())),
            (
                "aws-access-key",
                format!("{}{}", "AS", "IAQ7LM2XRT5VBN8KWD"),
            ),
            (
                "github-token",
                format!("token: {}_{}", "ghp", "a1B2".repeat(9)),
            ),
            (
                "github-token",
                format!("{}_{}", "github_pat", "x".repeat(82)),
            ),
            ("gitlab-token", format!("{}-{}", "glpat", "y".repeat(26))),
            ("slack-token", format!("{}-{}", "xoxb", "1234567890-abcdef")),
            (
                "slack-webhook",
                format!(
                    "https://hooks.slack.com/services/{}/{}/{}",
                    "T0ABC123",
                    "B0DEF456",
                    "z".repeat(24)
                ),
            ),
            (
                "stripe-live-key",
                format!("{}_{}", "sk_live", "a".repeat(24)),
            ),
            ("google-api-key", format!("{}{}", "AIza", "b".repeat(35))),
            (
                "anthropic-key",
                format!("{}-{}", "sk-ant-api03", "c".repeat(40)),
            ),
            ("openai-key", format!("{}-{}", "sk-proj", "d".repeat(24))),
            ("npm-token", format!("{}_{}", "npm", "e".repeat(36))),
            (
                "sendgrid-key",
                format!("SG.{}.{}", "f".repeat(22), "g".repeat(43)),
            ),
        ];
        for (rule, line) in &cases {
            assert_eq!(rules(line), vec![*rule], "{line}");
        }
    }

    #[test]
    fn near_misses_do_not_match() {
        let misses = [
            format!("{}{}", "AK", "IAQ7LM2XRT5VBN8KW"),
            format!("{}{}", "ak", "iaq7lm2xrt5vbn8kwd"),
            format!("-----BEGIN {}-----", "CERTIFICATE"),
            format!("-----BEGIN {}-----", "PUBLIC KEY"),
            format!("{}_{}", "sk_test", "a".repeat(24)),
            format!("{}_{}", "ghp", "a".repeat(35)),
            format!("{}{}", "AIza", "b".repeat(34)),
            "password = hunter2".to_string(),
            // AWS's documentation key.
            format!("{}{}", "AK", "IAIOSFODNN7EXAMPLE"),
        ];
        for line in &misses {
            assert!(rules(line).is_empty(), "{line}");
        }
    }

    #[test]
    fn fingerprints_hash_the_match_not_the_line() {
        let a = &scan_lines([(1, format!("key = {}", aws()).as_str())])[0];
        let b = &scan_lines([(9, format!("{} # other text", aws()).as_str())])[0];
        assert_eq!(a.fingerprint, b.fingerprint);
        let fp = a.fingerprint.clone().unwrap();
        assert_eq!(fp, fingerprint(&aws()));
        assert_eq!(fp.len(), 64);
        assert!(fp.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert!(!fp.contains(&aws()));
    }

    #[test]
    fn private_key_headers_get_no_fingerprint() {
        // The rule matches only the header, which every key of a type
        // shares: a hash of it would name them all.
        let header = format!("-----BEGIN RSA {}-----", "PRIVATE KEY");
        let hit = &scan_lines([(1, header.as_str())])[0];
        assert_eq!(hit.rule, "private-key");
        assert_eq!(hit.fingerprint, None);
        assert!(scan_lines([(1, aws().as_str())])[0].fingerprint.is_some());
    }

    #[test]
    fn fingerprint_is_sha256_hex() {
        assert_eq!(
            fingerprint("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn allow_markers_skip_the_line() {
        assert!(rules(&format!("{} # gitst:allow", aws())).is_empty());
        assert!(rules(&format!("{} // gitleaks:allow", aws())).is_empty());
    }

    #[test]
    fn one_hit_per_rule_per_line_with_line_numbers() {
        let two = format!("{} {}", aws(), aws());
        let npm = format!("{}_{}", "npm", "e".repeat(36));
        let hits = scan_lines([(3, two.as_str()), (7, "nothing"), (9, npm.as_str())]);
        let got: Vec<(&str, u32)> = hits.iter().map(|h| (h.rule, h.line)).collect();
        assert_eq!(got, vec![("aws-access-key", 3), ("npm-token", 9)]);
    }

    #[test]
    fn masking() {
        assert_eq!(mask("aws-access-key", &aws()), "AKIA••••••••••••8KWD");
        let long = format!("{}-{}", "sk-ant-api03", "c".repeat(60));
        let m = mask("anthropic-key", &long);
        assert_eq!(m.chars().count(), 24);
        assert!(m.starts_with("sk-a") && m.ends_with("cccc"), "{m}");
        assert_eq!(mask("slack-token", "xoxb-12345"), "xoxb•••");
        let header = format!("-----BEGIN RSA {}-----", "PRIVATE KEY");
        assert_eq!(mask("private-key", &header), header);
        let hit = &scan_lines([(1, aws().as_str())])[0];
        assert!(!hit.snippet.contains("Q7LM2XRT"), "{}", hit.snippet);
    }

    #[test]
    fn filename_rules() {
        let rule = |p: &str| check_path(p).map(|r| r.0);
        assert_eq!(rule(".env"), Some("env-file"));
        assert_eq!(rule("app/.env.local"), Some("env-file"));
        assert_eq!(rule(".env.production"), Some("env-file"));
        for p in [
            ".env.example",
            ".env.sample",
            "web/.env.template",
            ".env.dist",
            ".env.defaults",
            ".envrc",
            "env.txt",
        ] {
            assert_eq!(rule(p), None, "{p}");
        }
        assert_eq!(rule("home/.ssh/id_ed25519"), Some("ssh-private-key"));
        assert_eq!(rule("id_rsa.pub"), None);
        assert_eq!(rule("certs/store.p12"), Some("key-store"));
        assert_eq!(rule("vault.kdbx"), Some("key-store"));
        assert_eq!(rule("server.pem"), None);
        assert_eq!(rule("server.key"), None);
        assert_eq!(rule(".aws/credentials"), Some("credentials-file"));
        assert_eq!(rule("me/.aws/credentials"), Some("credentials-file"));
        assert_eq!(rule("docs/credentials"), None);
        assert_eq!(rule(".netrc"), Some("credentials-file"));
        assert_eq!(rule("infra/terraform.tfstate"), Some("terraform-state"));
        assert_eq!(rule("terraform.tfstate.backup"), Some("terraform-state"));
        assert_eq!(rule("untracked_dir/"), None);
    }

    #[test]
    fn allow_entry_matches_only_that_file() {
        assert_eq!(
            allow_entry("tests/fixtures/creds.txt"),
            "\"/tests/fixtures/creds.txt\""
        );
        let root = Path::new("/repo");
        let mut paths = vec![
            "a/#x", "a/!x", "a/*x", "a/?x", "a/[x]", "a/ x", "a/x ", "#top", "!top", "a/{x,y}",
            "a/x{", "a/}x",
        ];
        // On Windows `\` separates folders, so no file name holds one.
        if cfg!(not(windows)) {
            paths.push("a/x\\y");
        }
        for path in paths {
            let entry = allow_entry(path);
            let table: toml::Table = toml::from_str(&format!("k = {entry}")).unwrap();
            let pattern = table["k"].as_str().unwrap().to_string();
            assert!(valid_allow_pattern(&pattern), "{path}: {pattern}");
            let allow = allow_matcher(root, std::slice::from_ref(&pattern));
            assert!(is_allowed(&allow, path), "{path}: {pattern}");
            for sibling in ["a/xx", "a/x", "b/x", "top"] {
                if sibling != path {
                    assert!(
                        !is_allowed(&allow, sibling),
                        "{path} via {pattern} hit {sibling}"
                    );
                }
            }
        }
    }

    #[test]
    fn allow_patterns() {
        let allow = allow_matcher(
            Path::new("/repo"),
            &["tests/fixtures/".into(), "*.pem.example".into()],
        );
        assert!(is_allowed(&allow, "tests/fixtures/keys/a.txt"));
        assert!(is_allowed(&allow, "x/server.pem.example"));
        assert!(!is_allowed(&allow, "src/main.rs"));
        assert!(!is_allowed(&allow_matcher(Path::new("/repo"), &[]), ".env"));
        assert!(valid_allow_pattern("tests/**"));
        assert!(!valid_allow_pattern("a{b"));
    }
}
