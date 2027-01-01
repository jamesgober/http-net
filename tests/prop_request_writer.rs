//! `ClientConn::write_head` (borrowed parts, any `Output`) against
//! `send_request` with the equivalent `Request`: the same bytes, the same
//! error, the same plan for the body, and the same connection afterwards,
//! whatever the method, target, fields, body, and flags, valid or not, on a
//! fresh connection and behind a pipelined request.

use http_net::{
    BodyPlan, ClientConn, HttpError, Limits, OutgoingBody, Request, RequestHeadRef, ServerConn,
    ServerEvent,
};
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Body {
    /// No body; given to the borrowed head as `Empty` or `Full(0)`.
    None {
        as_full: bool,
    },
    Full(Vec<u8>),
    Length(Vec<u8>),
    Chunked(Vec<Vec<u8>>),
}

fn body() -> impl Strategy<Value = Body> {
    prop_oneof![
        any::<bool>().prop_map(|as_full| Body::None { as_full }),
        proptest::collection::vec(any::<u8>(), 1..32).prop_map(Body::Full),
        proptest::collection::vec(any::<u8>(), 0..32).prop_map(Body::Length),
        proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..8), 0..3)
            .prop_map(Body::Chunked),
    ]
}

fn method() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => prop::sample::select(vec![
            "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "CONNECT", "TRACE", "PURGE",
        ])
        .prop_map(str::to_string),
        1 => prop::sample::select(vec!["get", "BAD METHOD", "", "GET\r\n", "G\u{e9}T"])
            .prop_map(str::to_string),
        1 => "[ -~]{0,6}",
    ]
}

fn target() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => prop::sample::select(vec![
            "/", "/a?b=1", "/p%20q", "*", "a:443", "h:80", "http://h/x", "https://h:8443/y?z",
        ])
        .prop_map(str::to_string),
        1 => prop::sample::select(vec!["", "/a b", "/\u{1}", "/%zz", "a", "//x", "/\r\n"])
            .prop_map(str::to_string),
        1 => "[ -~]{0,8}",
    ]
}

/// Field names: plain tokens, `host` in two spellings, the reserved names,
/// `expect`, a credential, and names that are not tokens.
fn field_name() -> impl Strategy<Value = String> {
    prop_oneof![
        6 => "[a-z][a-z0-9-]{0,10}",
        2 => prop::sample::select(vec!["host", "Host"]).prop_map(str::to_string),
        1 => prop::sample::select(vec![
            "content-length", "Transfer-Encoding", "connection", "upgrade", "trailer",
            "keep-alive", "proxy-connection", "te", "expect", "authorization",
        ])
        .prop_map(str::to_string),
        1 => prop::sample::select(vec!["bad name", "", "x:y", "n\u{e9}"]).prop_map(str::to_string),
    ]
}

fn field_value() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        6 => "[!-~]([ -~]{0,20}[!-~])?".prop_map(String::into_bytes),
        2 => prop::sample::select(vec![&b"a"[..], b"a:80", b"[::1]:8080", b"bad host!", b"a b"])
            .prop_map(<[u8]>::to_vec),
        1 => Just(Vec::new()),
        1 => prop::sample::select(vec![
            &b" lead"[..], b"trail ", b"a\r\nInjected: 1", b"nul\x00", b"bare\rcr", b"lf\n", b"\x7f", b"\xff\xfe",
        ])
        .prop_map(<[u8]>::to_vec),
    ]
}

fn upgrade() -> impl Strategy<Value = Option<String>> {
    prop_oneof![
        6 => Just(None),
        1 => prop::sample::select(vec!["websocket", "foo/2", "h2c", "H2C", "bad proto", "", "a/"])
            .prop_map(|p| Some(p.to_string())),
    ]
}

/// The parts of a request that decide whether it is valid.
#[derive(Clone, Debug)]
struct Case {
    method: String,
    target: String,
    fields: Vec<(String, Vec<u8>)>,
    expect_continue: bool,
    upgrade: Option<String>,
}

/// A valid request: a method with a target it allows, one good `host`,
/// plain fields, and now and then an expectation or an upgrade offer.
fn valid_case() -> impl Strategy<Value = Case> {
    (
        prop::sample::select(vec![
            "GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS", "CONNECT", "PURGE",
        ]),
        prop::sample::select(vec![
            "/",
            "/a?b=1",
            "/p%20q",
            "http://h/x",
            "https://h:8443/y?z",
        ]),
        prop::sample::select(vec![&b"a"[..], b"a:80", b"[::1]:8080", b"api.example"]),
        proptest::collection::vec(
            (
                "[a-z][a-z0-9-]{0,10}",
                "[!-~]([ -~]{0,20}[!-~])?".prop_map(String::into_bytes),
            ),
            0..5,
        ),
        prop::bool::weighted(0.2),
        prop::option::weighted(0.2, prop::sample::select(vec!["websocket", "foo/2"])),
    )
        .prop_map(|(method, target, host, extra, expect_continue, upgrade)| {
            let target = if method == "CONNECT" { "a:443" } else { target };
            let mut fields = vec![("host".to_string(), host.to_vec())];
            fields.extend(extra);
            Case {
                method: method.to_string(),
                target: target.to_string(),
                fields,
                expect_continue,
                upgrade: upgrade.map(str::to_string),
            }
        })
}

/// Anything: methods, targets, fields, and offers, valid or not.
fn wild_case() -> impl Strategy<Value = Case> {
    (
        method(),
        target(),
        proptest::collection::vec((field_name(), field_value()), 0..6),
        any::<bool>(),
        upgrade(),
    )
        .prop_map(|(method, target, fields, expect_continue, upgrade)| Case {
            method,
            target,
            fields,
            expect_continue,
            upgrade,
        })
}

fn case() -> impl Strategy<Value = Case> {
    prop_oneof![3 => valid_case(), 1 => wild_case()]
}

/// A connection, fresh or with one request already outstanding (so the
/// request under test goes through the pipelining path).
fn connection(pipelined: bool) -> ClientConn {
    let mut conn = ClientConn::with_limits(Limits::new().with_pipeline_depth(4));
    if pipelined {
        conn.send_request(&Request::get("/first").header("host", "a"), &mut Vec::new())
            .unwrap();
    }
    conn
}

/// Everything observable on the connection, as text.
fn state(conn: &ClientConn) -> String {
    format!(
        "outstanding={} can_send={} waiting={} reusable={} upgraded={} {:?}",
        conn.outstanding(),
        conn.can_send(),
        conn.is_waiting_for_continue(),
        conn.is_reusable(),
        conn.is_upgraded(),
        conn.progress(),
    )
}

/// The events a response gives, as text.
fn events(conn: &mut ClientConn, response: &[u8]) -> String {
    let _ = conn.feed(response);
    let mut log = String::new();
    for _ in 0..12 {
        let e = format!("{:?}", conn.poll());
        let stop = e.contains("NeedInput")
            || e.contains("Idle")
            || e.contains("Closed")
            || e.starts_with("Err");
        log.push_str(&e);
        log.push('|');
        if stop {
            break;
        }
    }
    log
}

fn responses() -> impl Strategy<Value = &'static [u8]> {
    prop::sample::select(vec![
        &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"[..],
        b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n",
        b"HTTP/1.1 417 Expectation Failed\r\nContent-Length: 0\r\n\r\n",
        b"HTTP/1.1 101 Switching Protocols\r\nConnection: upgrade\r\nUpgrade: websocket\r\n\r\nframes",
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n",
        b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nrest",
    ])
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn prop_write_head_equals_send_request(
        case in case(),
        body in body(),
        close in any::<bool>(),
        pipelined in any::<bool>(),
        response in responses(),
        sent_before_end in any::<bool>(),
    ) {
        let Case { method, target, fields, expect_continue, upgrade } = case;
        // The owned request, built in the order the borrowed head promises.
        let mut request = Request::new(&method, &target);
        for (n, v) in &fields {
            request = request.header(n, v);
        }
        if expect_continue {
            request = request.expect_continue();
        }
        if let Some(p) = &upgrade {
            request = request.upgrade(p);
        }
        request = match &body {
            Body::None { .. } => request,
            Body::Full(b) => request.body(b.clone()),
            Body::Length(b) => request.content_length(b.len() as u64),
            Body::Chunked(_) => request.chunked(),
        };
        if close {
            request = request.close();
        }

        let borrowed: Vec<(&str, &[u8])> =
            fields.iter().map(|(n, v)| (n.as_str(), v.as_slice())).collect();
        let head = RequestHeadRef {
            method: &method,
            target: &target,
            fields: &borrowed,
            body: match &body {
                Body::None { as_full: false } => OutgoingBody::Empty,
                Body::None { as_full: true } => OutgoingBody::Full(0),
                Body::Full(b) => OutgoingBody::Full(b.len() as u64),
                Body::Length(b) => OutgoingBody::Length(b.len() as u64),
                Body::Chunked(_) => OutgoingBody::Chunked,
            },
            close,
            expect_continue,
            upgrade: upgrade.as_deref(),
        };

        let (mut owned, mut lent) = (connection(pipelined), connection(pipelined));
        let (mut out_owned, mut out_lent) = (Vec::new(), Vec::new());
        let sent = owned.send_request(&request, &mut out_owned);
        let plan = lent.write_head(&head, &mut out_lent);
        prop_assert_eq!(sent, plan.map(|_| ()), "the results differ");

        match plan {
            Err(_) => prop_assert!(out_lent.is_empty(), "bytes written on error"),
            Ok(plan) => {
                let expected = match &body {
                    Body::None { .. } => BodyPlan::None,
                    Body::Full(_) => BodyPlan::Raw,
                    Body::Length(_) | Body::Chunked(_) => BodyPlan::Stream,
                };
                prop_assert_eq!(plan, expected);
                if let Body::Full(b) = &body {
                    out_lent.extend_from_slice(b);
                }
            }
        }
        prop_assert_eq!(&out_owned, &out_lent, "the bytes differ");
        prop_assert_eq!(state(&owned), state(&lent));
        if plan.is_ok() {
            // What was accepted reads back on the server side (a pipelined
            // first request went to a scratch buffer, so this is the only one).
            let mut server = ServerConn::new();
            let _ = server.feed(&out_lent);
            match server.poll() {
                Ok(ServerEvent::Request(r)) => {
                    prop_assert_eq!(r.method_str(), method.as_str());
                    prop_assert_eq!(r.target(), target.as_str());
                }
                other => prop_assert!(false, "the server refused it: {:?}", other),
            }
        }

        // A streamed body, through the Vec calls on one side and the
        // Output calls on the other; sent before or after the response.
        let stream = |owned: &mut ClientConn, lent: &mut ClientConn, oo: &mut Vec<u8>, ol: &mut Vec<u8>| -> Result<(), TestCaseError> {
            let pieces: Vec<Vec<u8>> = match &body {
                Body::Length(b) => vec![b.clone()],
                Body::Chunked(c) => c.clone(),
                _ => vec![b"stray".to_vec()],
            };
            for piece in &pieces {
                let a = owned.send_body(piece, oo);
                let b = lent.send_body_into(piece, ol);
                prop_assert_eq!(a, b);
            }
            let a = owned.end_body(oo);
            let b = lent.end_body_into(ol);
            prop_assert_eq!(a, b);
            prop_assert_eq!(&*oo, &*ol);
            Ok(())
        };
        if sent_before_end {
            stream(&mut owned, &mut lent, &mut out_owned, &mut out_lent)?;
        }
        prop_assert_eq!(events(&mut owned, response), events(&mut lent, response));
        if !sent_before_end {
            stream(&mut owned, &mut lent, &mut out_owned, &mut out_lent)?;
        }
        prop_assert_eq!(state(&owned), state(&lent));
    }
}

#[test]
fn test_write_head_refuses_what_the_builder_refuses() {
    let mut conn = ClientConn::new();
    let mut out = Vec::new();
    let host: &[(&str, &[u8])] = &[("host", b"a")];
    let cases: &[(RequestHeadRef<'_>, HttpError)] = &[
        (
            RequestHeadRef::new("GET", "/", &[], OutgoingBody::Empty),
            HttpError::MissingHost,
        ),
        (
            RequestHeadRef::new("BAD METHOD", "/", host, OutgoingBody::Empty),
            HttpError::InvalidMethod,
        ),
        (
            RequestHeadRef::new(
                "GET",
                "/",
                &[("host", b"a"), ("x", b"a\r\nInjected: 1")],
                OutgoingBody::Empty,
            ),
            HttpError::BareCr,
        ),
        (
            RequestHeadRef::new(
                "GET",
                "/",
                &[("host", b"a"), ("content-length", b"3")],
                OutgoingBody::Chunked,
            ),
            HttpError::ReservedHeader,
        ),
        (
            RequestHeadRef::new(
                "GET",
                "/",
                &[("host", b"a"), ("Host", b"b")],
                OutgoingBody::Empty,
            ),
            HttpError::InvalidHost,
        ),
        (
            RequestHeadRef {
                upgrade: Some("h2c"),
                ..RequestHeadRef::new("GET", "/", host, OutgoingBody::Empty)
            },
            HttpError::UpgradeNotOffered,
        ),
    ];
    for (head, error) in cases {
        assert_eq!(conn.write_head(head, &mut out), Err(*error), "{head:?}");
        assert!(out.is_empty());
    }
    // A bad target is refused with the builder's error.
    let head = RequestHeadRef::new("GET", "/a b", host, OutgoingBody::Empty);
    let owned = ClientConn::new().send_request(
        &Request::new("GET", "/a b").header("host", "a"),
        &mut Vec::new(),
    );
    assert!(owned.is_err());
    assert_eq!(conn.write_head(&head, &mut out).map(|_| ()), owned);
    assert!(out.is_empty());
}

#[test]
fn test_debug_redacts_the_query_and_credentials() {
    let fields: &[(&str, &[u8])] = &[("host", b"a"), ("authorization", b"Bearer s3cret")];
    let head = RequestHeadRef::new("GET", "/login?token=abc", fields, OutgoingBody::Empty);
    let text = format!("{head:?}");
    assert!(
        !text.contains("s3cret") && !text.contains("token=abc"),
        "{text}"
    );
    assert!(text.contains("/login"), "{text}");
}
