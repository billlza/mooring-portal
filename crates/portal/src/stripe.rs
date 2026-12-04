//! Calls to Stripe's API, which the introductory offer makes, made with
//! the host's curl; and `stripe-cancel-configuration`, which makes the one
//! thing at Stripe that the operator cannot make in its Dashboard.
//!
//! The portal links no HTTP client and no TLS library: curl makes each
//! call. The restricted key reaches curl on its standard input, in its
//! configuration, never on its command line, which every user of the host
//! can read. curl is told to read no configuration of its own, to speak
//! HTTPS alone with TLS 1.2 or later, and to give up after [`MAX_SECS`];
//! what it prints is read for the reply's status and body, of at most
//! [`api::MAX_REPLY_BYTES`].

use std::fmt;
use std::io::{self, Read as _, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use portal_core::payment::stripe::api::{
    self, ApiKey, Method, Reply, Request, Transport, TransportError,
};

use crate::CommandError;

/// Where the host's curl is.
pub(crate) const CURL: &str = "/usr/bin/curl";
/// The longest a call may take, connecting included, in seconds.
const MAX_SECS: &str = "20";
/// The longest connecting may take, in seconds.
const CONNECT_SECS: &str = "10";
/// The most of curl's complaint that is kept, in bytes.
const MAX_COMPLAINT_BYTES: usize = 512;
/// The most curl may print after the body: a line break and the status.
const STATUS_BYTES: usize = 4;

/// Stripe's API, called with `program`, a curl, under a restricted key.
/// Its `Debug` output names the program and not the key.
pub(crate) struct Curl {
    program: PathBuf,
    key: ApiKey,
}

impl fmt::Debug for Curl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Curl")
            .field("program", &self.program)
            .finish_non_exhaustive()
    }
}

impl Curl {
    /// Calls with the curl at `program`, under `key`, once it is found to
    /// run: it is asked its version.
    pub(crate) fn at(program: &Path, key: ApiKey) -> Result<Self, CommandError> {
        let unusable = |source| CommandError::Curl {
            program: program.to_owned(),
            source,
        };
        let status = Command::new(program)
            .arg("--version")
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(unusable)?;
        if !status.success() {
            return Err(unusable(io::Error::other(format!(
                "asked its version, it ended with {status}"
            ))));
        }
        Ok(Self {
            program: program.to_owned(),
            key,
        })
    }

    /// curl's configuration for `request`: where it goes, the key, the
    /// version of the API, and a form's fields, which curl encodes.
    fn configuration(&self, request: &Request) -> String {
        let mut text = String::new();
        option(
            &mut text,
            "url",
            &format!("{}{}", api::API_ORIGIN, request.path),
        );
        option(&mut text, "user", &format!("{}:", self.key.expose()));
        option(
            &mut text,
            "header",
            &format!("Stripe-Version: {}", api::API_VERSION),
        );
        if request.method == Method::Post {
            if request.form.is_empty() {
                // A post with nothing to say says so: an empty form.
                option(&mut text, "data", "");
            }
            for (name, value) in &request.form {
                option(&mut text, "data-urlencode", &format!("{name}={value}"));
            }
        }
        text
    }
}

/// Appends the option `name` with `value` to `configuration`, quoted as
/// curl reads a quoted value: a backslash, a quote and the control
/// characters it names are escaped.
fn option(configuration: &mut String, name: &str, value: &str) {
    configuration.push_str(name);
    configuration.push_str(" = \"");
    for character in value.chars() {
        match character {
            '\\' => configuration.push_str("\\\\"),
            '"' => configuration.push_str("\\\""),
            '\n' => configuration.push_str("\\n"),
            '\r' => configuration.push_str("\\r"),
            '\t' => configuration.push_str("\\t"),
            '\u{b}' => configuration.push_str("\\v"),
            other => configuration.push(other),
        }
    }
    configuration.push_str("\"\n");
}

impl Transport for Curl {
    fn send(&self, request: &Request) -> Result<Reply, TransportError> {
        let mut child = Command::new(&self.program)
            // `--disable` must come first: no configuration of the host's
            // or a user's is read.
            .args([
                "--disable",
                "--silent",
                "--show-error",
                "--proto",
                "=https",
                "--tlsv1.2",
                "--max-time",
                MAX_SECS,
                "--connect-timeout",
                CONNECT_SECS,
                "--write-out",
                "\\n%{http_code}",
                "--config",
                "-",
            ])
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(TransportError::Unavailable)?;
        let outcome = converse(&mut child, &self.configuration(request));
        // Whatever came of it, curl is not left running.
        if outcome.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(TransportError::Unavailable)?;
        let (printed, complaint) = outcome?;
        if !status.success() {
            return Err(TransportError::Failed(complaint));
        }
        reply(&printed)
    }
}

/// Gives `child` its `configuration`, and reads what it prints and what it
/// complains of, each no further than any reply could reach.
fn converse(child: &mut Child, configuration: &str) -> Result<(Vec<u8>, String), TransportError> {
    let mut stdin = child.stdin.take().ok_or(TransportError::Garbled)?;
    stdin
        .write_all(configuration.as_bytes())
        .map_err(TransportError::Unavailable)?;
    // Closing it ends the configuration.
    drop(stdin);
    let stdout = child.stdout.take().ok_or(TransportError::Garbled)?;
    let limit = api::MAX_REPLY_BYTES + STATUS_BYTES;
    let mut printed = Vec::new();
    stdout
        .take(u64::try_from(limit + 1).unwrap_or(u64::MAX))
        .read_to_end(&mut printed)
        .map_err(TransportError::Unavailable)?;
    if printed.len() > limit {
        return Err(TransportError::Garbled);
    }
    let stderr = child.stderr.take().ok_or(TransportError::Garbled)?;
    let mut complaint = Vec::new();
    stderr
        .take(u64::try_from(MAX_COMPLAINT_BYTES).unwrap_or(u64::MAX))
        .read_to_end(&mut complaint)
        .map_err(TransportError::Unavailable)?;
    Ok((printed, plain(&complaint)))
}

/// What curl printed, read as Stripe's reply: the body, a line break, and
/// the status.
fn reply(printed: &[u8]) -> Result<Reply, TransportError> {
    let end = printed
        .iter()
        .rposition(|byte| *byte == b'\n')
        .ok_or(TransportError::Garbled)?;
    let (body, status) = (&printed[..end], &printed[end + 1..]);
    let status: u16 = std::str::from_utf8(status)
        .ok()
        .and_then(|text| text.parse().ok())
        .filter(|status| (100..600).contains(status))
        .ok_or(TransportError::Garbled)?;
    Ok(Reply {
        status,
        body: body.to_vec(),
    })
}

/// curl's complaint as one line of printable text.
fn plain(complaint: &[u8]) -> String {
    String::from_utf8_lossy(complaint)
        .trim()
        .chars()
        .map(|character| {
            if character.is_ascii_graphic() || character == ' ' {
                character
            } else {
                ' '
            }
        })
        .collect()
}

/// `stripe-cancel-configuration`: makes at Stripe, with the key in the file
/// `key`, the configuration of the customer portal under which a
/// subscriber to the introductory offer may cancel, once every period they
/// are held to is paid; its page links back to the subscription page at
/// `origin`. Prints its id, for the catalogue.
pub(crate) fn cancel_configuration(
    key: &Path,
    origin: &str,
    program: &Path,
    out: &mut dyn Write,
) -> Result<(), CommandError> {
    let origin = portal_web::PublicOrigin::parse(origin)?;
    let key = crate::payments::stripe_key(key)?;
    let livemode = key.livemode();
    let curl = Curl::at(program, key)?;
    let reply = curl
        .send(&api::cancel_configuration(&format!(
            "{origin}/subscription"
        )))
        .map_err(|error| CommandError::Stripe(error.into()))?;
    let made = api::read_configuration(&reply).map_err(CommandError::Stripe)?;
    writeln!(
        out,
        "made the customer portal configuration {made} at Stripe, in its {}: put it in the \
         catalogue as the introductory offer's cancel_portal_configuration",
        if livemode { "live mode" } else { "test mode" }
    )?;
    Ok(())
}
