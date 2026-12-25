//! The credential helper of Git: the other end of the secret file.
//!
//! Git starts `<service binary> git-credential <secret file> get`, writes its question to standard
//! input and reads the login from standard output. The path of the file is an argument, because a
//! path is not a secret.

use std::io::{Read, Write};
use std::path::Path;

/// The first argument with which Git starts the service binary as its helper.
pub const HELPER_COMMAND: &str = "git-credential";

/// Answers one question of Git. `words` are the arguments after [`HELPER_COMMAND`].
///
/// The question does not change the answer: the caller bound the helper to one operation and one
/// host. After the login Git also says `store` or `erase`; Vault keeps nothing, so they do nothing.
///
/// # Errors
///
/// Returns a text without credential material when the arguments, the question or the secret file
/// cannot be used, or when Git does not take the answer.
pub fn answer(
    words: &[String],
    question: &mut impl Read,
    reply: &mut impl Write,
) -> Result<(), &'static str> {
    let [secret_file, action] = words else {
        return Err("expected the secret file and the action of Git");
    };
    question
        .read_to_end(&mut Vec::new())
        .map_err(|_error| "cannot read the credential request")?;
    if action != "get" {
        return Ok(());
    }
    let secret = std::fs::read_to_string(Path::new(secret_file))
        .map_err(|_error| "cannot read the secret file")?;
    let value = |key: &str| {
        secret
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap_or_default()
    };
    write!(
        reply,
        "username={}\npassword={}\n",
        value("username="),
        value("password=")
    )
    .and_then(|()| reply.flush())
    .map_err(|_error| "Git did not take the answer")
}

/// Whether a shell reads `path` as one word that stands for itself. Git gives the helper line to
/// `/bin/sh`, so any other path would start something else than Vault meant.
pub(crate) fn is_plain_path(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|text| {
            text.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/._-+".contains(&byte))
        })
}
