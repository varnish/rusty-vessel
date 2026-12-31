// Copyright (c) 2026 Varnish Software AS
// SPDX-License-Identifier: MIT OR Apache-2.0

//! The synthetic workload: record types and transaction shapes modelled
//! on what an HTTP cache logs per request.
//!
//! Generating a request ([`generate`]) is kept apart from emitting it, so
//! a dry run can price the generator alone.

use std::net::{IpAddr, Ipv4Addr};

use rusty_vessel::channel::Channel;
use rusty_vessel::node::local::{LogTime, NodeError};
use rusty_vessel::registry::{RecordTypeRegistry, RegistrationError};
use rusty_vessel::rusty_vessel_record;

rusty_vessel_record!(Begin {
    name: "Begin",
    fields: {
        kind: enum(Req, Bereq),
        parent: u64,
    }
});

rusty_vessel_record!(ReqStart {
    name: "ReqStart",
    fields: {
        client_ip: ip,
        client_port: u16,
        listener: str,
    }
});

rusty_vessel_record!(ReqMethod {
    name: "ReqMethod",
    fields: {
        method: enum(Get, Head, Post),
    }
});

rusty_vessel_record!(ReqUrl {
    name: "ReqURL",
    fields: {
        url: str,
    }
});

rusty_vessel_record!(ReqProtocol {
    name: "ReqProtocol",
    fields: {
        protocol: str,
    }
});

rusty_vessel_record!(ReqHeader {
    name: "ReqHeader",
    fields: {
        header: t,
    }
});

rusty_vessel_record!(VclCall {
    name: "VCL_call",
    fields: {
        method: str,
    }
});

rusty_vessel_record!(VclReturn {
    name: "VCL_return",
    fields: {
        action: str,
    }
});

rusty_vessel_record!(RespStatus {
    name: "RespStatus",
    fields: {
        status: u16,
    }
});

rusty_vessel_record!(RespHeader {
    name: "RespHeader",
    fields: {
        header: t,
    }
});

rusty_vessel_record!(Timestamp {
    name: "Timestamp",
    prefix: event,
    fields: {
        event: str,
        since_start: f64,
        since_last: f64,
    }
});

rusty_vessel_record!(Acct {
    name: "Acct",
    fields: {
        header_rx: u64,
        body_rx: u64,
        header_tx: u64,
        body_tx: u64,
    }
});

rusty_vessel_record!(End {
    name: "End",
    fields: {
        ok: u8,
    }
});

/// Every record type of the workload, registered.
pub struct Records {
    begin: Begin,
    req_start: ReqStart,
    req_method: ReqMethod,
    req_url: ReqUrl,
    req_protocol: ReqProtocol,
    req_header: ReqHeader,
    vcl_call: VclCall,
    vcl_return: VclReturn,
    resp_status: RespStatus,
    resp_header: RespHeader,
    timestamp: Timestamp,
    acct: Acct,
    end: End,
}

/// A small, fast generator. The workload wants variety, not quality.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    #[inline]
    pub fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

const URLS: [&str; 16] = [
    "/",
    "/index.html",
    "/favicon.ico",
    "/api/v1/users/4711",
    "/api/v1/items?page=3&per_page=50",
    "/api/v2/search?q=shared+memory+log&sort=relevance",
    "/static/css/site.5f3a9c.css",
    "/static/js/app.91be02.js",
    "/static/img/logo.png",
    "/static/img/hero/2026/launch-banner-2400w.webp",
    "/products/outdoor/tents/4-person/alpine-ridge-pro",
    "/articles/2026/12/a-long-read-about-caching-and-its-discontents",
    "/login",
    "/health",
    "/feed.xml",
    "/robots.txt",
];

const HOSTS: [&str; 4] = [
    "www.example.com",
    "api.example.com",
    "static.example.net",
    "shop.example.org",
];

const USER_AGENTS: [&str; 4] = [
    "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/19.1 Safari/605.1.15",
    "curl/8.14.1",
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36",
];

const CONTENT_TYPES: [&str; 4] = [
    "text/html; charset=utf-8",
    "application/json",
    "image/webp",
    "text/css",
];

const CONTENT_LENGTHS: [(&str, u64); 4] = [
    ("512", 512),
    ("4096", 4096),
    ("18233", 18233),
    ("1048576", 1_048_576),
];

/// One synthetic request: what the emit functions log.
pub struct Request {
    method: ReqMethodMethod,
    url: &'static str,
    host: &'static str,
    user_agent: &'static str,
    client_ip: IpAddr,
    client_port: u16,
    status: u16,
    hit: bool,
    content_type: &'static str,
    content_length: (&'static str, u64),
    time_process: f64,
    time_resp: f64,
}

/// Draw one request. About one in 64 answers 503, which is what a
/// selective query in the benchmark matches on.
#[inline]
pub fn generate(rng: &mut Rng) -> Request {
    let r = rng.next();
    let s = rng.next();
    Request {
        method: match r & 15 {
            0 => ReqMethodMethod::Post,
            1 => ReqMethodMethod::Head,
            _ => ReqMethodMethod::Get,
        },
        url: URLS[((r >> 4) & 15) as usize],
        host: HOSTS[((r >> 8) & 3) as usize],
        user_agent: USER_AGENTS[((r >> 10) & 3) as usize],
        client_ip: IpAddr::V4(Ipv4Addr::new(203, 0, (r >> 12) as u8, (r >> 20) as u8)),
        client_port: (r >> 28) as u16 | 1024,
        status: match (r >> 44) & 63 {
            0 => 503,
            1 | 2 => 404,
            3..=6 => 304,
            _ => 200,
        },
        hit: (r >> 50) & 3 != 0,
        content_type: CONTENT_TYPES[((r >> 52) & 3) as usize],
        content_length: CONTENT_LENGTHS[((r >> 54) & 3) as usize],
        time_process: (s & 0xffff) as f64 * 1e-6,
        time_resp: ((s >> 16) & 0xffff) as f64 * 1e-6,
    }
}

/// Records each emit function writes, for the caller's accounting.
pub const SMALL_RECORDS: u64 = 3;
pub const REQUEST_HEAD_RECORDS: u64 = 16;
pub const RESPONSE_RECORDS: u64 = 21;
pub const FETCH_RECORDS: u64 = 28;

impl Records {
    pub fn register(registry: &RecordTypeRegistry) -> Result<Self, RegistrationError> {
        Ok(Records {
            begin: Begin::register(registry)?,
            req_start: ReqStart::register(registry)?,
            req_method: ReqMethod::register(registry)?,
            req_url: ReqUrl::register(registry)?,
            req_protocol: ReqProtocol::register(registry)?,
            req_header: ReqHeader::register(registry)?,
            vcl_call: VclCall::register(registry)?,
            vcl_return: VclReturn::register(registry)?,
            resp_status: RespStatus::register(registry)?,
            resp_header: RespHeader::register(registry)?,
            timestamp: Timestamp::register(registry)?,
            acct: Acct::register(registry)?,
            end: End::register(registry)?,
        })
    }

    /// The smallest transaction worth the name, [`SMALL_RECORDS`] long.
    /// Next to nothing is written, so what it costs is what a
    /// transaction costs to open and finalize.
    pub fn emit_small(
        &self,
        ch: &mut Channel,
        mut ts: Option<&mut LogTime>,
        req: &Request,
    ) -> Result<(), NodeError> {
        self.req_method
            .write_ts(ch, ts.as_deref_mut(), req.method)?;
        self.req_url.write_ts(ch, ts.as_deref_mut(), req.url)?;
        self.resp_status.write_ts(ch, ts, req.status)
    }

    /// A client request up to the point where a cache has looked the
    /// object up: [`REQUEST_HEAD_RECORDS`] records.
    pub fn emit_request_head(
        &self,
        ch: &mut Channel,
        mut ts: Option<&mut LogTime>,
        req: &Request,
    ) -> Result<(), NodeError> {
        let header = |ch: &mut Channel, ts: Option<&mut LogTime>, name: &str, value: &str| {
            self.req_header.write_ts(ch, ts, name, ": ", value)
        };
        self.begin
            .write_ts(ch, ts.as_deref_mut(), BeginKind::Req, 0)?;
        self.timestamp
            .write_ts(ch, ts.as_deref_mut(), "Start", 0.0, 0.0)?;
        self.req_start.write_ts(
            ch,
            ts.as_deref_mut(),
            req.client_ip,
            req.client_port,
            "http-443",
        )?;
        self.req_method
            .write_ts(ch, ts.as_deref_mut(), req.method)?;
        self.req_url.write_ts(ch, ts.as_deref_mut(), req.url)?;
        self.req_protocol
            .write_ts(ch, ts.as_deref_mut(), "HTTP/1.1")?;
        header(ch, ts.as_deref_mut(), "Host", req.host)?;
        header(ch, ts.as_deref_mut(), "User-Agent", req.user_agent)?;
        header(
            ch,
            ts.as_deref_mut(),
            "Accept",
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )?;
        header(ch, ts.as_deref_mut(), "Accept-Encoding", "gzip, br, zstd")?;
        header(ch, ts.as_deref_mut(), "Accept-Language", "en-US,en;q=0.5")?;
        header(
            ch,
            ts.as_deref_mut(),
            "Cookie",
            "session=9f8c2b7e41d04c6f8a3e5b1d7c9e0f21; theme=dark; consent=1",
        )?;
        header(ch, ts.as_deref_mut(), "X-Forwarded-For", "198.51.100.23")?;
        header(ch, ts.as_deref_mut(), "Connection", "keep-alive")?;
        self.vcl_call.write_ts(ch, ts.as_deref_mut(), "RECV")?;
        self.vcl_return.write_ts(ch, ts, "hash")
    }

    /// The rest of a client request, from the lookup's outcome to the
    /// response sent: [`RESPONSE_RECORDS`] records.
    pub fn emit_response(
        &self,
        ch: &mut Channel,
        mut ts: Option<&mut LogTime>,
        req: &Request,
    ) -> Result<(), NodeError> {
        let header = |ch: &mut Channel, ts: Option<&mut LogTime>, name: &str, value: &str| {
            self.resp_header.write_ts(ch, ts, name, ": ", value)
        };
        self.vcl_call
            .write_ts(ch, ts.as_deref_mut(), if req.hit { "HIT" } else { "MISS" })?;
        self.vcl_return.write_ts(
            ch,
            ts.as_deref_mut(),
            if req.hit { "deliver" } else { "fetch" },
        )?;
        self.timestamp.write_ts(
            ch,
            ts.as_deref_mut(),
            "Process",
            req.time_process,
            req.time_process,
        )?;
        self.resp_status
            .write_ts(ch, ts.as_deref_mut(), req.status)?;
        header(
            ch,
            ts.as_deref_mut(),
            "Date",
            "Thu, 31 Dec 2026 12:00:00 GMT",
        )?;
        header(ch, ts.as_deref_mut(), "Content-Type", req.content_type)?;
        header(
            ch,
            ts.as_deref_mut(),
            "Content-Length",
            req.content_length.0,
        )?;
        header(
            ch,
            ts.as_deref_mut(),
            "Last-Modified",
            "Tue, 29 Dec 2026 08:15:42 GMT",
        )?;
        header(ch, ts.as_deref_mut(), "ETag", "\"5f3a9c-91be02-4711\"")?;
        header(
            ch,
            ts.as_deref_mut(),
            "Cache-Control",
            "public, max-age=300, stale-while-revalidate=60",
        )?;
        header(ch, ts.as_deref_mut(), "Vary", "Accept-Encoding")?;
        header(ch, ts.as_deref_mut(), "X-Varnish", "32770 98312")?;
        header(ch, ts.as_deref_mut(), "Age", "17")?;
        header(ch, ts.as_deref_mut(), "Via", "1.1 cache-1 (Varnish/9.0)")?;
        header(ch, ts.as_deref_mut(), "Accept-Ranges", "bytes")?;
        header(ch, ts.as_deref_mut(), "Connection", "keep-alive")?;
        self.vcl_call.write_ts(ch, ts.as_deref_mut(), "DELIVER")?;
        self.vcl_return.write_ts(ch, ts.as_deref_mut(), "deliver")?;
        self.timestamp.write_ts(
            ch,
            ts.as_deref_mut(),
            "Resp",
            req.time_process + req.time_resp,
            req.time_resp,
        )?;
        self.acct
            .write_ts(ch, ts.as_deref_mut(), 412, 0, 388, req.content_length.1)?;
        self.end.write_ts(ch, ts, 1)
    }

    /// A backend fetch, the child transaction of a request that missed:
    /// [`FETCH_RECORDS`] records.
    pub fn emit_fetch(
        &self,
        ch: &mut Channel,
        mut ts: Option<&mut LogTime>,
        req: &Request,
        parent: u64,
    ) -> Result<(), NodeError> {
        let bereq = |ch: &mut Channel, ts: Option<&mut LogTime>, name: &str, value: &str| {
            self.req_header.write_ts(ch, ts, name, ": ", value)
        };
        let beresp = |ch: &mut Channel, ts: Option<&mut LogTime>, name: &str, value: &str| {
            self.resp_header.write_ts(ch, ts, name, ": ", value)
        };
        self.begin
            .write_ts(ch, ts.as_deref_mut(), BeginKind::Bereq, parent)?;
        self.timestamp
            .write_ts(ch, ts.as_deref_mut(), "Start", 0.0, 0.0)?;
        self.req_method
            .write_ts(ch, ts.as_deref_mut(), req.method)?;
        self.req_url.write_ts(ch, ts.as_deref_mut(), req.url)?;
        self.req_protocol
            .write_ts(ch, ts.as_deref_mut(), "HTTP/1.1")?;
        bereq(ch, ts.as_deref_mut(), "Host", req.host)?;
        bereq(ch, ts.as_deref_mut(), "User-Agent", req.user_agent)?;
        bereq(ch, ts.as_deref_mut(), "Accept-Encoding", "gzip")?;
        bereq(ch, ts.as_deref_mut(), "X-Forwarded-For", "198.51.100.23")?;
        bereq(ch, ts.as_deref_mut(), "X-Varnish", "98313")?;
        self.vcl_call
            .write_ts(ch, ts.as_deref_mut(), "BACKEND_FETCH")?;
        self.vcl_return.write_ts(ch, ts.as_deref_mut(), "fetch")?;
        self.timestamp.write_ts(
            ch,
            ts.as_deref_mut(),
            "Bereq",
            req.time_process * 0.1,
            req.time_process * 0.1,
        )?;
        self.resp_status
            .write_ts(ch, ts.as_deref_mut(), req.status)?;
        beresp(
            ch,
            ts.as_deref_mut(),
            "Date",
            "Thu, 31 Dec 2026 12:00:00 GMT",
        )?;
        beresp(ch, ts.as_deref_mut(), "Content-Type", req.content_type)?;
        beresp(
            ch,
            ts.as_deref_mut(),
            "Content-Length",
            req.content_length.0,
        )?;
        beresp(
            ch,
            ts.as_deref_mut(),
            "Last-Modified",
            "Tue, 29 Dec 2026 08:15:42 GMT",
        )?;
        beresp(ch, ts.as_deref_mut(), "ETag", "\"5f3a9c-91be02-4711\"")?;
        beresp(
            ch,
            ts.as_deref_mut(),
            "Cache-Control",
            "public, max-age=300, stale-while-revalidate=60",
        )?;
        beresp(ch, ts.as_deref_mut(), "Server", "origin/3.2.1")?;
        beresp(ch, ts.as_deref_mut(), "Vary", "Accept-Encoding")?;
        self.timestamp.write_ts(
            ch,
            ts.as_deref_mut(),
            "Beresp",
            req.time_process * 0.8,
            req.time_process * 0.7,
        )?;
        self.vcl_call
            .write_ts(ch, ts.as_deref_mut(), "BACKEND_RESPONSE")?;
        self.vcl_return.write_ts(ch, ts.as_deref_mut(), "deliver")?;
        self.timestamp.write_ts(
            ch,
            ts.as_deref_mut(),
            "BerespBody",
            req.time_process * 0.9,
            req.time_process * 0.1,
        )?;
        self.acct
            .write_ts(ch, ts.as_deref_mut(), 301, 0, 356, req.content_length.1)?;
        self.end.write_ts(ch, ts, 1)
    }
}
