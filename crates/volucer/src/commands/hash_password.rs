//! `volucer hash-password`: the hash a `[basic_auth]` table's `users`, or a `users_file` line, takes.

use std::io::{IsTerminal, Read};

use volucer_core::basic_auth::HashAlgorithm;
use volucer_server::ServerError;

/// Read a password and print its hash, which is the only thing written to standard output.
pub(crate) fn hash_password(argon2id: bool) -> Result<(), ServerError> {
    let password = read_password()?;
    if password.is_empty() {
        return Err(refused("the password is empty".to_string()));
    }
    let algorithm = if argon2id {
        HashAlgorithm::Argon2id
    } else {
        HashAlgorithm::Bcrypt
    };
    let hash =
        volucer_core::basic_auth::hash_password(password.as_bytes(), algorithm).map_err(refused)?;
    println!("{hash}");
    Ok(())
}

/// Never from the command line, where it would stay in the shell's history.
fn read_password() -> Result<String, ServerError> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        let mut input = String::new();
        stdin.lock().read_to_string(&mut input)?;
        let line = input
            .trim_start_matches('\u{feff}')
            .split(['\r', '\n'])
            .next();
        return Ok(line.unwrap_or_default().to_string());
    }
    let password = rpassword::prompt_password("Password: ")?;
    if rpassword::prompt_password("Again: ")? != password {
        return Err(refused("the passwords differ".to_string()));
    }
    Ok(password)
}

fn refused(reason: String) -> ServerError {
    ServerError::Probe { reason }
}
