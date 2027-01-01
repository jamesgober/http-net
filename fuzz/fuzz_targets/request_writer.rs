//! `ClientConn::write_head` (a request head from borrowed parts) against
//! `send_request` with the equivalent `Request`, from arbitrary methods,
//! targets, fields, bodies, and flags, on a fresh connection or behind a
//! pipelined request.
//! Oracle: both give the same result, the same bytes, and the same
//! connection state, and the streamed body calls (`send_body_into`,
//! `end_body_into` against `send_body`, `end_body`) agree too. The borrowed
//! writer must refuse exactly what the builder refuses and write nothing
//! when it does; whatever it accepts, the crate's own server reads back to
//! the same method and target.

#![no_main]

use arbitrary::Arbitrary;
use http_net::{
    BodyPlan, ClientConn, Limits, OutgoingBody, Request, RequestHeadRef, ServerConn, ServerEvent,
};
use libfuzzer_sys::fuzz_target;

#[derive(Arbitrary, Debug, Clone, Copy)]
enum Mode {
    Empty,
    FullZero,
    Full,
    Length,
    Chunked,
}

#[derive(Arbitrary, Debug)]
struct Input {
    method: String,
    target: String,
    /// Put a valid `host` first, so more inputs get past the host check.
    with_host: bool,
    fields: Vec<(String, Vec<u8>)>,
    body: Vec<u8>,
    mode: Mode,
    close: bool,
    expect_continue: bool,
    upgrade: Option<String>,
    pipelined: bool,
    /// The streamed body, in pieces.
    pieces: Vec<Vec<u8>>,
}

fn connection(pipelined: bool) -> ClientConn {
    let mut conn = ClientConn::with_limits(Limits::new().with_pipeline_depth(4));
    if pipelined {
        let first = Request::get("/first").header("host", "a");
        assert!(conn.send_request(&first, &mut Vec::new()).is_ok());
    }
    conn
}

fn state(conn: &ClientConn) -> String {
    format!(
        "{} {} {} {} {} {:?}",
        conn.outstanding(),
        conn.can_send(),
        conn.is_waiting_for_continue(),
        conn.is_reusable(),
        conn.is_upgraded(),
        conn.progress(),
    )
}

fuzz_target!(|input: Input| {
    let mut fields: Vec<(&str, &[u8])> = Vec::with_capacity(input.fields.len() + 1);
    if input.with_host {
        fields.push(("host", b"a"));
    }
    fields.extend(input.fields.iter().map(|(n, v)| (n.as_str(), v.as_slice())));

    let mut request = Request::new(&input.method, &input.target);
    for &(n, v) in &fields {
        request = request.header(n, v);
    }
    if input.expect_continue {
        request = request.expect_continue();
    }
    if let Some(p) = &input.upgrade {
        request = request.upgrade(p);
    }
    let body_len = input.body.len() as u64;
    request = match input.mode {
        Mode::Empty | Mode::FullZero => request,
        Mode::Full => request.body(input.body.clone()),
        Mode::Length => request.content_length(body_len),
        Mode::Chunked => request.chunked(),
    };
    if input.close {
        request = request.close();
    }
    let head = RequestHeadRef {
        method: &input.method,
        target: &input.target,
        fields: &fields,
        body: match input.mode {
            Mode::Empty => OutgoingBody::Empty,
            Mode::FullZero => OutgoingBody::Full(0),
            Mode::Full => OutgoingBody::Full(body_len),
            Mode::Length => OutgoingBody::Length(body_len),
            Mode::Chunked => OutgoingBody::Chunked,
        },
        close: input.close,
        expect_continue: input.expect_continue,
        upgrade: input.upgrade.as_deref(),
    };

    let (mut owned, mut lent) = (connection(input.pipelined), connection(input.pipelined));
    let (mut out_owned, mut out_lent) = (Vec::new(), Vec::new());
    let sent = owned.send_request(&request, &mut out_owned);
    let plan = lent.write_head(&head, &mut out_lent);
    assert_eq!(sent, plan.map(|_| ()), "the results differ for {head:?}");
    let plan = match plan {
        Ok(plan) => plan,
        Err(_) => {
            assert!(out_lent.is_empty(), "bytes written on error");
            assert_eq!(state(&owned), state(&lent));
            return;
        }
    };
    if plan == BodyPlan::Raw {
        out_lent.extend_from_slice(&input.body);
    }
    assert_eq!(out_owned, out_lent, "the bytes differ for {head:?}");
    assert_eq!(state(&owned), state(&lent));

    if plan == BodyPlan::Stream {
        for piece in &input.pieces {
            let a = owned.send_body(piece, &mut out_owned);
            let b = lent.send_body_into(piece, &mut out_lent);
            assert_eq!(a, b);
        }
        assert_eq!(owned.end_body(&mut out_owned), lent.end_body_into(&mut out_lent));
        assert_eq!(out_owned, out_lent);
        assert_eq!(state(&owned), state(&lent));
    }

    // What was accepted reads back on the server side (the pipelined
    // request, if any, was written to a scratch buffer, so this is the only
    // request here).
    let mut server = ServerConn::with_limits(
        Limits::new()
            .with_max_start_line(1 << 20)
            .with_max_header_bytes(1 << 20)
            .with_max_headers(65_536)
            .with_max_field_line(1 << 20),
    );
    let _ = server.feed(&out_lent);
    match server.poll() {
        Ok(ServerEvent::Request(r)) => {
            assert_eq!(r.method_str(), input.method.as_str());
            assert_eq!(r.target(), input.target.as_str());
        }
        other => panic!("the server refused {head:?}: {other:?}"),
    }
});
