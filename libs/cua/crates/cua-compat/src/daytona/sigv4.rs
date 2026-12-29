//! Checks AWS Signature Version 4 on requests to the build-context store: the
//! whole request (method, path, query, signed headers and payload), against
//! the secret of the access key it names.

use hmac::{Hmac, Mac};
use http::HeaderMap;
use http::header::{self, HeaderName};
use http::request::Parts;
use sha2::{Digest, Sha256};

const ALGORITHM: &str = "AWS4-HMAC-SHA256";
/// How far a request's date may be from the gateway's clock.
const SKEW_S: i64 = 15 * 60;
/// Longest `<size>;chunk-signature=<hex>` line of an `aws-chunked` body.
const MAX_CHUNK_HEAD: usize = 1024;

/// Why a request is refused: an S3 error code and a message.
#[derive(Debug, PartialEq, Eq)]
pub struct Denied(pub &'static str, pub &'static str);

/// What the signature says about the body.
#[derive(Debug)]
pub enum Payload {
    /// `UNSIGNED-PAYLOAD`: TLS alone protects it.
    Unsigned,
    /// The SHA-256 (lowercase hex) it must have.
    Sha256(String),
    /// `aws-chunked`, each chunk signed when there is a signer.
    Chunked(Option<ChunkSigner>),
}

/// The parts of the `Authorization` header.
struct Authorization<'a> {
    access_key: &'a str,
    /// `<date>/<region>/s3/aws4_request`.
    scope: &'a str,
    signed: Vec<&'a str>,
    signature: &'a str,
}

fn authorization(h: &HeaderMap) -> Option<Authorization<'_>> {
    let rest = h
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix(ALGORITHM)?;
    let field = |name: &str| {
        rest.split(',')
            .find_map(|f| f.trim().strip_prefix(name)?.strip_prefix('='))
    };
    let (access_key, scope) = field("Credential")?.split_once('/')?;
    Some(Authorization {
        access_key,
        scope,
        signed: field("SignedHeaders")?.split(';').collect(),
        signature: field("Signature")?,
    })
}

/// The access key id a request names (not yet proven).
pub fn access_key(h: &HeaderMap) -> Option<&str> {
    Some(authorization(h)?.access_key)
}

/// Checks the signature of a request made with `secret` at `now` (unix
/// seconds), and says how to check its body.
pub fn verify(req: &Parts, secret: &str, now: i64) -> Result<Payload, Denied> {
    const MALFORMED: Denied = Denied(
        "AuthorizationHeaderMalformed",
        "The authorization header is malformed",
    );
    const MISMATCH: Denied = Denied(
        "SignatureDoesNotMatch",
        "The request signature does not match",
    );
    let auth = authorization(&req.headers).ok_or(MALFORMED)?;
    let scope: Vec<&str> = auth.scope.split('/').collect();
    let [day, region, "s3", "aws4_request"] = scope[..] else {
        return Err(MALFORMED);
    };
    let text = |name: &str| req.headers.get(name).and_then(|v| v.to_str().ok());
    let date = text("x-amz-date").ok_or(MALFORMED)?;
    let at = unix_time(date).ok_or(MALFORMED)?;
    if !date.starts_with(day) || day.len() != 8 {
        return Err(MALFORMED);
    }
    if (now - at).abs() > SKEW_S {
        return Err(Denied(
            "RequestTimeTooSkewed",
            "The request time is too far from the server's",
        ));
    }
    // S3 wants the host and every x-amz- header signed.
    let is_signed = |n: &str| auth.signed.contains(&n);
    if !is_signed("host")
        || !req
            .headers
            .keys()
            .map(HeaderName::as_str)
            .filter(|n| n.starts_with("x-amz-"))
            .all(is_signed)
    {
        return Err(Denied(
            "AccessDenied",
            "There were headers present in the request which were not signed",
        ));
    }
    let content = text("x-amz-content-sha256").ok_or(Denied(
        "InvalidRequest",
        "Missing required header for this request: x-amz-content-sha256",
    ))?;
    let mut headers = String::new();
    for name in &auth.signed {
        headers.push_str(&format!(
            "{name}:{}\n",
            header_text(req, name).ok_or(MISMATCH)?
        ));
    }
    let canonical = format!(
        "{}\n{}\n{}\n{headers}\n{}\n{content}",
        req.method,
        req.uri.path(),
        canonical_query(req.uri.query().unwrap_or_default()).ok_or(MISMATCH)?,
        auth.signed.join(";"),
    );
    let mut key = hmac(format!("AWS4{secret}").as_bytes(), day);
    for part in [region, "s3", "aws4_request"] {
        key = hmac(&key, part);
    }
    let want = hex::encode(hmac(
        &key,
        &format!(
            "{ALGORITHM}\n{date}\n{}\n{}",
            auth.scope,
            hex::encode(Sha256::digest(canonical))
        ),
    ));
    if !crate::auth::same(auth.signature, &want) {
        return Err(MISMATCH);
    }
    match content {
        "UNSIGNED-PAYLOAD" => Ok(Payload::Unsigned),
        "STREAMING-UNSIGNED-PAYLOAD-TRAILER" => Ok(Payload::Chunked(None)),
        "STREAMING-AWS4-HMAC-SHA256-PAYLOAD" => Ok(Payload::Chunked(Some(ChunkSigner {
            key,
            head: format!("{ALGORITHM}-PAYLOAD\n{date}\n{}", auth.scope),
            previous: want,
        }))),
        hash if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Ok(Payload::Sha256(hash.to_ascii_lowercase()))
        }
        _ => Err(Denied(
            "InvalidRequest",
            "This x-amz-content-sha256 is not supported",
        )),
    }
}

fn hmac(key: &[u8], data: &str) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("hmac key");
    mac.update(data.as_bytes());
    mac.finalize().into_bytes().into()
}

/// The unix time of an `x-amz-date` (`20260101T000000Z`).
fn unix_time(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 16 || !s.is_ascii() || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |r: std::ops::Range<usize>| {
        let d = &s[r];
        d.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| d.parse::<u16>().ok())?
    };
    let small = |r| n(r).and_then(|v| u8::try_from(v).ok());
    let month = time::Month::try_from(small(4..6)?).ok()?;
    let date = time::Date::from_calendar_date(i32::from(n(0..4)?), month, small(6..8)?).ok()?;
    let at = date
        .with_hms(small(9..11)?, small(11..13)?, small(13..15)?)
        .ok()?;
    Some(at.assume_utc().unix_timestamp())
}

/// A header's values, joined, with runs of spaces made one.
fn header_text(req: &Parts, name: &str) -> Option<String> {
    let mut values = Vec::new();
    for v in req.headers.get_all(name) {
        let words: Vec<&str> = v.to_str().ok()?.split_ascii_whitespace().collect();
        values.push(words.join(" "));
    }
    if values.is_empty() {
        // HTTP/2 names the host in the URI.
        let host = req.uri.authority().filter(|_| name == "host")?;
        values.push(host.to_string());
    }
    Some(values.join(","))
}

/// The query with each name and value encoded the one way S3 signs, sorted.
fn canonical_query(q: &str) -> Option<String> {
    let mut pairs = Vec::new();
    for p in q.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = p.split_once('=').unwrap_or((p, ""));
        pairs.push((reencode(k)?, reencode(v)?));
    }
    pairs.sort();
    let pairs: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
    Some(pairs.join("&"))
}

fn reencode(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        let b = if b == b'%' {
            let mut digit = || char::from(bytes.next()?).to_digit(16);
            u8::try_from(digit()? * 16 + digit()?).ok()?
        } else {
            b
        };
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    Some(out)
}

/// Signs the chunks of an `aws-chunked` body, each over the one before.
#[derive(Debug)]
pub struct ChunkSigner {
    key: [u8; 32],
    head: String,
    previous: String,
}

impl ChunkSigner {
    fn check(&mut self, chunk_sha256: &[u8], signature: &str) -> bool {
        let want = hex::encode(hmac(
            &self.key,
            &format!(
                "{}\n{}\n{}\n{}",
                self.head,
                self.previous,
                hex::encode(Sha256::digest(b"")),
                hex::encode(chunk_sha256)
            ),
        ));
        let ok = crate::auth::same(signature, &want);
        self.previous = want;
        ok
    }
}

/// Decodes an `aws-chunked` body as it arrives
/// (`<hex>[;chunk-signature=<sig>]\r\n<data>\r\n ... 0\r\n<trailers>\r\n\r\n`).
pub struct Dechunk {
    signer: Option<ChunkSigner>,
    state: State,
    /// The line being read, or the line end after a chunk's data.
    line: Vec<u8>,
    signature: String,
    sha256: Sha256,
}

enum State {
    Head,
    Data(u64),
    DataEnd,
    Done,
}

impl Dechunk {
    pub fn new(signer: Option<ChunkSigner>) -> Dechunk {
        Dechunk {
            signer,
            state: State::Head,
            line: Vec::new(),
            signature: String::new(),
            sha256: Sha256::new(),
        }
    }

    /// Takes the next bytes of the body and returns the ones that are data
    /// (at most as many).
    pub fn feed(&mut self, mut raw: &[u8]) -> Result<Vec<u8>, &'static str> {
        let mut out = Vec::with_capacity(raw.len());
        while !raw.is_empty() {
            match self.state {
                State::Head => {
                    self.line.push(raw[0]);
                    raw = &raw[1..];
                    if self.line.ends_with(b"\r\n") {
                        self.chunk_head()?;
                    } else if self.line.len() > MAX_CHUNK_HEAD {
                        return Err("bad chunk header");
                    }
                }
                State::Data(left) => {
                    let n = usize::try_from(left).map_or(raw.len(), |l| l.min(raw.len()));
                    let (data, rest) = raw.split_at(n);
                    raw = rest;
                    out.extend_from_slice(data);
                    if self.signer.is_some() {
                        self.sha256.update(data);
                    }
                    self.state = State::Data(left - n as u64);
                    if left == n as u64 {
                        self.chunk_end()?;
                        self.state = State::DataEnd;
                    }
                }
                State::DataEnd => {
                    self.line.push(raw[0]);
                    raw = &raw[1..];
                    if self.line.len() == 2 {
                        if self.line != b"\r\n" {
                            return Err("bad chunk end");
                        }
                        self.line.clear();
                        self.state = State::Head;
                    }
                }
                // Trailers (checksums) are not used.
                State::Done => break,
            }
        }
        Ok(out)
    }

    fn chunk_head(&mut self) -> Result<(), &'static str> {
        let line = std::mem::take(&mut self.line);
        let line = std::str::from_utf8(&line).map_err(|_| "bad chunk header")?;
        let (size, ext) = line
            .trim_end()
            .split_once(';')
            .unwrap_or((line.trim_end(), ""));
        let size = u64::from_str_radix(size.trim(), 16).map_err(|_| "bad chunk size")?;
        self.signature = ext
            .trim()
            .strip_prefix("chunk-signature=")
            .unwrap_or_default()
            .to_string();
        self.state = State::Data(size);
        if size == 0 {
            self.chunk_end()?;
            self.state = State::Done;
        }
        Ok(())
    }

    fn chunk_end(&mut self) -> Result<(), &'static str> {
        let sha256 = self.sha256.finalize_reset();
        let ok = self
            .signer
            .as_mut()
            .is_none_or(|s| s.check(&sha256, &self.signature));
        ok.then_some(()).ok_or("bad chunk signature")
    }

    /// Whether the last chunk arrived.
    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // The examples of the S3 documentation ("Authenticating Requests: Using
    // the Authorization Header", "Signature Calculations ... Chunked Upload").
    const KEY: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    const NOW: i64 = 1_369_353_600; // 2013-05-24T00:00:00Z

    fn request(
        method: &str,
        uri: &str,
        headers: &[(&'static str, &str)],
        signature: &str,
    ) -> Parts {
        let mut names: Vec<&str> = headers.iter().map(|(n, _)| *n).collect();
        names.push("x-amz-date");
        names.sort_unstable();
        let mut r = http::Request::builder()
            .method(method)
            .uri(uri)
            .header("x-amz-date", "20130524T000000Z")
            .header(
                "authorization",
                format!(
                    "{ALGORITHM} Credential={KEY}/20130524/us-east-1/s3/aws4_request,SignedHeaders={},Signature={signature}",
                    names.join(";")
                ),
            );
        for (n, v) in headers {
            r = r.header(*n, *v);
        }
        r.body(()).unwrap().into_parts().0
    }

    const HOST: (&str, &str) = ("host", "examplebucket.s3.amazonaws.com");
    const NO_BODY: (&str, &str) = ("x-amz-content-sha256", EMPTY);
    const LIST: &str = "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7";

    #[test]
    fn the_documented_signatures_verify() {
        for r in [
            request(
                "GET",
                "/test.txt",
                &[HOST, ("range", "bytes=0-9"), NO_BODY],
                "f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41",
            ),
            request(
                "GET",
                "/?lifecycle",
                &[HOST, NO_BODY],
                "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543",
            ),
            request("GET", "/?prefix=J&max-keys=2", &[HOST, NO_BODY], LIST),
        ] {
            assert_eq!(access_key(&r.headers), Some(KEY));
            let p = verify(&r, SECRET, NOW).unwrap();
            assert!(matches!(p, Payload::Sha256(h) if h == EMPTY));
        }
    }

    #[test]
    fn any_change_to_the_request_is_refused() {
        let code = |r: &Parts, secret: &str, now: i64| verify(r, secret, now).unwrap_err().0;
        let uri = "/?max-keys=2&prefix=J";
        let ok = request("GET", uri, &[HOST, NO_BODY], LIST);
        verify(&ok, SECRET, NOW).unwrap();
        assert_eq!(code(&ok, "other", NOW), "SignatureDoesNotMatch");
        assert_eq!(code(&ok, SECRET, NOW + 901), "RequestTimeTooSkewed");
        assert_eq!(code(&ok, SECRET, NOW - 901), "RequestTimeTooSkewed");
        for r in [
            request("DELETE", uri, &[HOST, NO_BODY], LIST),
            request("GET", "/?max-keys=2&prefix=K", &[HOST, NO_BODY], LIST),
            request("GET", "/x?max-keys=2&prefix=J", &[HOST, NO_BODY], LIST),
            request("GET", uri, &[("host", "other"), NO_BODY], LIST),
            request(
                "GET",
                uri,
                &[HOST, ("x-amz-content-sha256", "UNSIGNED-PAYLOAD")],
                LIST,
            ),
            request("GET", uri, &[HOST, NO_BODY], "00"),
            request("GET", uri, &[HOST, NO_BODY], ""),
        ] {
            assert_eq!(code(&r, SECRET, NOW), "SignatureDoesNotMatch");
        }
        let mut extra = request("GET", uri, &[HOST, NO_BODY], LIST);
        extra.headers.insert("x-amz-acl", "x".parse().unwrap());
        assert_eq!(code(&extra, SECRET, NOW), "AccessDenied");
        let mut none = request("GET", uri, &[HOST, NO_BODY], LIST);
        none.headers.remove("authorization");
        assert_eq!(code(&none, SECRET, NOW), "AuthorizationHeaderMalformed");
    }

    #[test]
    fn dates_parse_strictly() {
        assert_eq!(unix_time("20130524T000000Z"), Some(NOW));
        for bad in [
            "",
            "20130524T000000",
            "20131324T000000Z",
            "2013052+T000000Z",
            "20130524T250000Z",
        ] {
            assert_eq!(unix_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn signed_chunks_verify_and_a_changed_one_is_refused() {
        let signer = || {
            let r = request(
                "PUT",
                "/examplebucket/chunkObject.txt",
                &[
                    ("content-encoding", "aws-chunked"),
                    ("content-length", "66824"),
                    ("host", "s3.amazonaws.com"),
                    ("x-amz-content-sha256", "STREAMING-AWS4-HMAC-SHA256-PAYLOAD"),
                    ("x-amz-decoded-content-length", "66560"),
                    ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
                ],
                "4f232c4386841ef735655705268965c44a0e4690baa4adea153f7db9fa80a0a9",
            );
            match verify(&r, SECRET, NOW).unwrap() {
                Payload::Chunked(Some(s)) => s,
                p => panic!("{p:?}"),
            }
        };
        let mut body = Vec::new();
        for (len, sig) in [
            (
                65536,
                "ad80c730a21e5b8d04586a2213dd63b9a0e99e0e2307b0ade35a65485a288648",
            ),
            (
                1024,
                "0055627c9e194cb4542bae2aa5492e3c1575bbb81b612b7d234b86a503ef5497",
            ),
            (
                0,
                "b6c6ea8a5354eaf15b3cb7646744f4275b71ea724fed81ceb9323e279d449df9",
            ),
        ] {
            body.extend_from_slice(format!("{len:x};chunk-signature={sig}\r\n").as_bytes());
            body.extend_from_slice(&vec![b'a'; len]);
            body.extend_from_slice(b"\r\n");
        }
        let mut d = Dechunk::new(Some(signer()));
        let mut got = Vec::new();
        for part in body.chunks(1000) {
            got.extend(d.feed(part).unwrap());
        }
        assert!(d.is_done());
        assert_eq!(got, vec![b'a'; 66560]);
        body[70_000 - 4_000] = b'b';
        let mut d = Dechunk::new(Some(signer()));
        assert_eq!(d.feed(&body), Err("bad chunk signature"));
    }

    fn dechunk(raw: &[u8]) -> Result<Vec<u8>, &'static str> {
        let mut d = Dechunk::new(None);
        let out = d.feed(raw)?;
        if d.is_done() {
            Ok(out)
        } else {
            Err("truncated")
        }
    }

    #[test]
    fn aws_chunked_bodies_decode() {
        let body = b"5\r\nhello\r\n6;chunk-signature=abc\r\n world\r\n0\r\nx-amz-checksum-crc32:AAAA\r\n\r\n";
        assert_eq!(dechunk(body).unwrap(), b"hello world");
        assert!(dechunk(b"5\r\nhel").is_err());
        assert!(dechunk(b"zz\r\n").is_err());
        assert!(dechunk(b"1\r\nabc").is_err());
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]
        #[test]
        fn dechunk_never_panics(b in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..200)) {
            let _ = dechunk(&b);
        }

        #[test]
        fn dechunk_roundtrips(
            chunks in proptest::collection::vec(proptest::collection::vec(proptest::prelude::any::<u8>(), 1..40), 0..6),
            step in 1usize..50,
        ) {
            let mut enc = Vec::new();
            for c in &chunks {
                enc.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
                enc.extend_from_slice(c);
                enc.extend_from_slice(b"\r\n");
            }
            enc.extend_from_slice(b"0\r\n\r\n");
            let mut d = Dechunk::new(None);
            let mut got = Vec::new();
            for part in enc.chunks(step) {
                got.extend(d.feed(part).unwrap());
            }
            prop_assert!(d.is_done());
            prop_assert_eq!(got, chunks.concat());
        }
    }
}
