//! The key the introductory offer is sold with, as `serve` reads it, and
//! the calls curl makes with it: what curl is told, on its command line
//! and on its standard input, and how what it prints is read. A program
//! that stands in for curl answers as told and keeps what it was given;
//! no test reaches Stripe.

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use portal_core::payment::stripe::StripeId;
use portal_core::payment::stripe::api::{
    self, ApiKey, ApiKeyError, Method, Request, Transport, TransportError,
};

use super::Fixture;
use super::paying::SECRET;
use crate::CommandError;
use crate::payments::load;
use crate::stripe::{Curl, cancel_configuration};

/// A restricted key of Stripe's test mode. The keys made up for the tests
/// keep to at most 23 characters after the prefix: GitHub's push protection
/// took a made-up live key with 26 for a real one and refused the push,
/// while those with 23 went through.
const TEST_KEY: &str = "rk_test_51SynthKey0123456789";
/// One of its live mode.
const LIVE_KEY: &str = "rk_live_51SynthKey0123456789";

/// A program that stands in for curl, in its own directory: asked its
/// version, it answers; asked to call, it keeps its arguments and its
/// standard input there, prints `printed`, complains of `complaint` and
/// ends with `status`.
struct StandIn {
    dir: tempfile::TempDir,
}

impl StandIn {
    fn new(printed: &[u8], complaint: &str, status: u8) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("printed"), printed).unwrap();
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = --version ]; then exit 0; fi\n\
             printf '%s\\n' \"$@\" > '{dir}/args'\n\
             cat > '{dir}/configuration'\n\
             cat '{dir}/printed'\n\
             printf '%s' '{complaint}' >&2\n\
             exit {status}\n",
            dir = dir.path().display()
        );
        let program = dir.path().join("curl");
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        Self { dir }
    }

    /// One that answers with `status` and `body`, as curl prints them.
    fn answering(status: u16, body: &str) -> Self {
        Self::new(format!("{body}\n{status}").as_bytes(), "", 0)
    }

    fn program(&self) -> PathBuf {
        self.dir.path().join("curl")
    }

    fn curl(&self) -> Curl {
        Curl::at(&self.program(), ApiKey::parse(TEST_KEY).unwrap()).unwrap()
    }

    /// The arguments it was last given, a line each.
    fn args(&self) -> String {
        fs::read_to_string(self.dir.path().join("args")).unwrap()
    }

    /// What it last read on its standard input.
    fn configuration(&self) -> String {
        fs::read_to_string(self.dir.path().join("configuration")).unwrap()
    }
}

fn sid(text: &str) -> StripeId {
    StripeId::parse(text).unwrap()
}

#[test]
fn the_key_reaches_curl_on_its_standard_input_and_never_its_command_line() {
    let stand_in = StandIn::answering(200, r#"{"id":"cs_test_1","status":"open"}"#);
    let reply = stand_in
        .curl()
        .send(&api::checkout_state(&sid("cs_test_1")))
        .unwrap();
    assert_eq!(reply.status, 200);
    assert_eq!(reply.body, br#"{"id":"cs_test_1","status":"open"}"#);
    let args = stand_in.args();
    assert!(!args.contains("rk_"), "{args}");
    assert_eq!(
        args,
        "--disable\n--silent\n--show-error\n--proto\n=https\n--tlsv1.2\n--max-time\n20\n\
         --connect-timeout\n10\n--write-out\n\\n%{http_code}\n--config\n-\n"
    );
    assert_eq!(
        stand_in.configuration(),
        format!(
            "url = \"https://api.stripe.com/v1/checkout/sessions/cs_test_1\"\n\
             user = \"{TEST_KEY}:\"\n\
             header = \"Stripe-Version: 2026-10-28.endive\"\n"
        )
    );
    // Nor is it in what the transport prints of itself.
    assert!(!format!("{:?}", stand_in.curl()).contains("rk_"));
}

#[test]
fn a_form_is_given_field_by_field_for_curl_to_encode() {
    let stand_in = StandIn::answering(200, "{}");
    let request = Request {
        method: Method::Post,
        path: "/v1/checkout/sessions".to_owned(),
        form: vec![
            ("line_items[0][price]", "price_1Synth".to_owned()),
            (
                "custom_text[submit][message]",
                "首期 £8.00 \"quoted\" back\\slash\nnew line\ttab".to_owned(),
            ),
        ],
    };
    stand_in.curl().send(&request).unwrap();
    let configuration = stand_in.configuration();
    assert!(configuration.contains(
        "data-urlencode = \"line_items[0][price]=price_1Synth\"\n\
         data-urlencode = \"custom_text[submit][message]=首期 £8.00 \\\"quoted\\\" \
         back\\\\slash\\nnew line\\ttab\"\n"
    ));
    // Each value is one line of the configuration, whatever it holds.
    assert_eq!(configuration.lines().count(), 5);
    // A post with no fields is still a post: of an empty form.
    stand_in
        .curl()
        .send(&api::expire_checkout(&sid("cs_test_1")))
        .unwrap();
    assert!(stand_in.configuration().ends_with(
        "url = \"https://api.stripe.com/v1/checkout/sessions/cs_test_1/expire\"\n\
         user = \"rk_test_51SynthKey0123456789:\"\n\
         header = \"Stripe-Version: 2026-10-28.endive\"\n\
         data = \"\"\n"
    ));
}

#[test]
fn what_curl_prints_is_a_reply_or_it_is_refused() {
    // A refusal is a reply like any other: the status says it.
    let refused = StandIn::answering(403, r#"{"error":{"type":"invalid_request_error"}}"#)
        .curl()
        .send(&api::checkout_state(&sid("cs_test_1")))
        .unwrap();
    assert_eq!(refused.status, 403);
    // A failure is curl's own words, on one line, and no more of them.
    let failed = StandIn::new(
        b"\n000",
        "curl: (7) Failed to connect to api.stripe.com\nport 443\x07",
        7,
    )
    .curl()
    .send(&api::checkout_state(&sid("cs_test_1")));
    assert!(
        matches!(
            &failed,
            Err(TransportError::Failed(said))
                if said == "curl: (7) Failed to connect to api.stripe.com port 443 "
        ),
        "{failed:?}"
    );
    for garbled in [
        b"no status".to_vec(),
        b"{}\nabc".to_vec(),
        b"{}\n99".to_vec(),
        b"{}\n600".to_vec(),
        vec![b'x'; api::MAX_REPLY_BYTES + 5],
    ] {
        let read = StandIn::new(&garbled, "", 0)
            .curl()
            .send(&api::checkout_state(&sid("cs_test_1")));
        assert!(
            matches!(read, Err(TransportError::Garbled)),
            "{:?}: {read:?}",
            String::from_utf8_lossy(&garbled[..garbled.len().min(20)])
        );
    }
    // The longest reply there can be is read whole.
    let longest = format!("{}\n200", "x".repeat(api::MAX_REPLY_BYTES));
    let read = StandIn::new(longest.as_bytes(), "", 0)
        .curl()
        .send(&api::checkout_state(&sid("cs_test_1")))
        .unwrap();
    assert_eq!(read.body.len(), api::MAX_REPLY_BYTES);
}

#[test]
fn a_curl_that_cannot_be_run_is_found_before_it_is_needed() {
    let fixture = Fixture::new();
    let missing = fixture.dir.path().join("no-curl");
    let refused = Curl::at(&missing, ApiKey::parse(TEST_KEY).unwrap()).unwrap_err();
    assert!(
        matches!(&refused, CommandError::Curl { program, .. } if *program == missing),
        "{refused:?}"
    );
    assert!(refused.to_string().starts_with(&format!(
        "cannot run {}, which calls Stripe for the introductory offer:",
        missing.display()
    )));
    let failing = fixture.file_with_mode("curl", b"#!/bin/sh\nexit 3\n", 0o700);
    let refused = Curl::at(&failing, ApiKey::parse(TEST_KEY).unwrap()).unwrap_err();
    assert!(
        refused
            .to_string()
            .ends_with("asked its version, it ended with exit status: 3"),
        "{refused}"
    );
}

/// The demonstration's catalogue with the introductory offer, in the mode
/// `livemode`, as a file only its owner can change.
fn offering(fixture: &Fixture, livemode: bool) -> PathBuf {
    let written = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../contract/fixtures/payments/introductory.json"),
    )
    .unwrap();
    let (name, written) = if livemode {
        let live = written.replace("\"livemode\": false", "\"livemode\": true");
        assert_ne!(live, written);
        ("introductory-live.json", live)
    } else {
        ("introductory-test.json", written)
    };
    fixture.file_with_mode(name, written.as_bytes(), 0o644)
}

#[test]
fn serve_takes_a_key_for_a_catalogue_with_the_offer_and_for_no_other() {
    let fixture = Fixture::new();
    let secret = fixture.file_with_mode("whsec", SECRET.as_bytes(), 0o600);
    let key = fixture.file_with_mode("stripe-key", format!("{TEST_KEY}\n").as_bytes(), 0o400);
    let stand_in = StandIn::answering(200, "{}");
    let offer = offering(&fixture, false);
    let loaded = load(&offer, &secret, Some(&key), &stand_in.program()).unwrap();
    assert!(!format!("{loaded:?}").contains("rk_test"));
    // Without the key, the offer could not be sold; without the offer,
    // the key would be held for nothing.
    for (catalogue, key, said) in [
        (
            offer.clone(),
            None,
            "the catalogue makes an introductory offer, whose checkouts the portal opens at \
             Stripe: give the restricted key it opens them with (--stripe-api-key)",
        ),
        (
            fixture.catalogue(),
            Some(key.as_path()),
            "the catalogue makes no introductory offer, and nothing else calls Stripe: give no \
             key (--stripe-api-key)",
        ),
    ] {
        let refused = load(&catalogue, &secret, key, &stand_in.program()).unwrap_err();
        assert_eq!(refused.to_string(), said);
    }
}

#[test]
fn serve_refuses_a_key_it_should_not_hold_and_repeats_none() {
    let fixture = Fixture::new();
    let secret = fixture.file_with_mode("whsec", SECRET.as_bytes(), 0o600);
    let stand_in = StandIn::answering(200, "{}");
    let refused = |catalogue: &Path, contents: &[u8], mode: u32| -> CommandError {
        let key = fixture.file_with_mode("stripe-key", contents, mode);
        load(catalogue, &secret, Some(&key), &stand_in.program()).unwrap_err()
    };
    let test = offering(&fixture, false);
    // Readable by others.
    for mode in [0o640, 0o604, 0o644] {
        let open = refused(&test, TEST_KEY.as_bytes(), mode);
        assert!(
            matches!(open, CommandError::StripeKeyFileOpen { mode: m, .. } if m == mode),
            "{open:?}"
        );
        assert!(open.to_string().contains("restrict it with `chmod 600`"));
    }
    // A secret key, anything else, and a file longer than any key.
    for (contents, why) in [
        (
            b"sk_test_51SynthSecret0123456789".to_vec(),
            ApiKeyError::Secret,
        ),
        (b"rk_test_short".to_vec(), ApiKeyError::Malformed),
        (
            b"pk_test_51SynthPublishable01234".to_vec(),
            ApiKeyError::Malformed,
        ),
        (vec![0xff, 0xfe], ApiKeyError::Malformed),
        (
            format!("{TEST_KEY}\n{}", " ".repeat(4_096)).into_bytes(),
            ApiKeyError::Malformed,
        ),
    ] {
        let error = refused(&test, &contents, 0o600);
        assert!(
            matches!(error, CommandError::StripeKey { source, .. } if source == why),
            "{error:?}"
        );
        let said = error.to_string();
        assert!(!said.contains("Synth"), "{said}");
    }
    // A key of the other mode than the catalogue's.
    let live = offering(&fixture, true);
    let error = refused(&live, TEST_KEY.as_bytes(), 0o600);
    assert!(
        error.to_string().ends_with(
            "holds a key of Stripe's test mode, and the catalogue is of its live mode: \
                        give the key of the catalogue's mode"
        ),
        "{error}"
    );
    let error = refused(&test, LIVE_KEY.as_bytes(), 0o600);
    assert!(
        error
            .to_string()
            .contains("holds a key of Stripe's live mode, and the catalogue is of its test mode"),
        "{error}"
    );
    assert!(
        load(
            &live,
            &secret,
            Some(&fixture.file_with_mode("live-key", LIVE_KEY.as_bytes(), 0o600)),
            &stand_in.program()
        )
        .is_ok()
    );
}

#[test]
fn the_cancelling_configuration_is_made_once_and_its_id_printed() {
    let fixture = Fixture::new();
    let key = fixture.file_with_mode("stripe-key", TEST_KEY.as_bytes(), 0o600);
    let stand_in = StandIn::answering(
        200,
        r#"{"id":"bpc_1SynthMade","object":"billing_portal.configuration"}"#,
    );
    let mut out = Vec::new();
    cancel_configuration(
        &key,
        "https://Portal.Example",
        &stand_in.program(),
        &mut out,
    )
    .unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "made the customer portal configuration bpc_1SynthMade at Stripe, in its test mode: put \
         it in the catalogue as the introductory offer's cancel_portal_configuration\n"
    );
    let configuration = stand_in.configuration();
    for field in [
        "url = \"https://api.stripe.com/v1/billing_portal/configurations\"\n",
        "data-urlencode = \"features[subscription_cancel][enabled]=true\"\n",
        "data-urlencode = \"features[subscription_cancel][mode]=at_period_end\"\n",
        "data-urlencode = \"login_page[enabled]=false\"\n",
        "data-urlencode = \"default_return_url=https://portal.example/subscription\"\n",
    ] {
        assert!(configuration.contains(field), "{field}");
    }
    // Stripe's refusal, and a key that may not be used, are said; nothing
    // is printed as made.
    let refusing = StandIn::answering(
        403,
        r#"{"error":{"type":"invalid_request_error","code":"secret_code","message":"rk_test_..."}}"#,
    );
    let mut out = Vec::new();
    let error = cancel_configuration(
        &key,
        "https://portal.example",
        &refusing.program(),
        &mut out,
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Stripe did not make the configuration: Stripe refused the request with status 403, type \
         invalid_request_error, code secret_code"
    );
    assert!(out.is_empty());
    let open = fixture.file_with_mode("open-key", TEST_KEY.as_bytes(), 0o644);
    assert!(matches!(
        cancel_configuration(
            &open,
            "https://portal.example",
            &stand_in.program(),
            &mut out
        ),
        Err(CommandError::StripeKeyFileOpen { .. })
    ));
    assert!(matches!(
        cancel_configuration(&key, "portal.example", &stand_in.program(), &mut out),
        Err(CommandError::Origin(_))
    ));
}
