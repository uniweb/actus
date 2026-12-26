//! Response compression (gzip / brotli). Behind the `compression` feature.
//!
//! Build a [`CompressionLayer`] and hand it to [`crate::Server::with_compression`].
//! For each response Actus picks an encoding from the request's
//! `Accept-Encoding` (preferring brotli when offered), and — if the body is of a
//! compressible type — compresses it, setting `Content-Encoding` and appending
//! `Vary: Accept-Encoding`.
//!
//! * A **buffered** body (JSON, `reply::bytes`, an error's problem document) is
//!   compressed whole, when it is above a size threshold and gets smaller.
//! * A **streamed** body (`reply::stream`) is compressed as it is sent, when its
//!   reply names a compressible `Content-Type`; a stream with none is sent as it
//!   is. Whenever the stream pauses, and every 64 KiB of it, all it gave is sent,
//!   so a client never waits for what the compressor holds back. At the default
//!   quality, brotli holds under 4 MB for it, whatever its chunks, and gzip under
//!   0.5 MB (measured 2026-12-26). The size threshold does not apply, since a
//!   stream's length is not known. A stream that fails is cut without the
//!   encoding's end, so a client can tell it from one that finished.
//!
//! Never compressed: a Server-Sent Events stream, whose events are small and
//! which would hold a compressor's memory (megabytes, for brotli) for as long as
//! the client stays; a part of a body, sent with `Content-Range`; a reply that
//! already has a `Content-Encoding`; and one sent with `Cache-Control:
//! no-transform`.
//!
//! ```ignore
//! use actus::prelude::*;
//! Server::new(router).with_compression(CompressionLayer::new());        // defaults
//! Server::new(router).with_compression(CompressionLayer::new().min_size(256).prefer_gzip());
//! ```

use actus_reply::{BodyStream, ReplyData, ReplySpec};
use bytes::Bytes;
use futures_util::Stream;
use http::{HeaderValue, Response, header};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

/// Negotiated content-encoding for a response.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Encoding {
    Brotli,
    Gzip,
    Identity,
}

impl Encoding {
    /// Its name in `Content-Encoding`, or `None` for a body sent as it is.
    fn name(self) -> Option<&'static str> {
        match self {
            Encoding::Brotli => Some("br"),
            Encoding::Gzip => Some("gzip"),
            Encoding::Identity => None,
        }
    }
}

/// A response-compression policy. See the [module docs](self).
#[derive(Clone, Debug)]
pub struct CompressionLayer {
    min_size: usize,
    prefer_brotli: bool,
    brotli_quality: u32,
}

/// Default brotli compression quality. 4 is the speed/ratio sweet spot for
/// per-request dynamic content: quality 11 is 10-100× slower for only ~5%
/// additional savings.
const DEFAULT_BROTLI_QUALITY: u32 = 4;

/// How far back brotli looks for a repetition, as a power of two, in a buffered body: 4 MiB.
const BROTLI_WINDOW: u32 = 22;

/// The same in a streamed body, whose compressor is held for as long as the client takes to read
/// it: 1 MiB. What it sends is 0.2% to 2% larger than with the buffered window (measured over 36 MB
/// of prose).
const BROTLI_STREAM_WINDOW: u32 = 20;

/// The largest size hint a stream's brotli is given. Brotli sizes its tables by the hint, as by the
/// size of a whole body, and from 1 MiB on it takes larger ones: at quality 4, a hash table about
/// 4 MB larger. A stream holds it for as long as the client reads, so a first chunk of 1 MiB or more
/// is hinted as less.
const STREAM_HINT_MAX: usize = (1 << 20) - 1;

/// How much of a stream is compressed at a time: under a millisecond's work. A stream is flushed
/// every `STEP` of it, as it is when it pauses: brotli keeps what it needs to end a block until it
/// ends one, and may take 2 MiB before it gives anything.
const STEP: usize = 64 * 1024;

impl Default for CompressionLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl CompressionLayer {
    /// Defaults: compress responses of at least 1 KiB, prefer brotli when
    /// the client's `Accept-Encoding` offers it (brotli compresses tighter;
    /// gzip is the universal fallback), brotli quality 4.
    pub fn new() -> Self {
        Self {
            min_size: 1024,
            prefer_brotli: true,
            brotli_quality: DEFAULT_BROTLI_QUALITY,
        }
    }

    /// Don't compress buffered bodies smaller than `bytes`. Below the threshold
    /// the encoder's framing overhead and the CPU cost outweigh the savings (and
    /// a small response usually fits in one packet anyway). A streamed body's
    /// size is not known when it starts, so this does not apply to one.
    pub fn min_size(mut self, bytes: usize) -> Self {
        self.min_size = bytes;
        self
    }

    /// When the client offers both `gzip` and `br`, choose gzip. (Brotli is
    /// the default — it's tighter, especially for JSON, at a small CPU cost.)
    pub fn prefer_gzip(mut self) -> Self {
        self.prefer_brotli = false;
        self
    }

    /// Brotli compression quality (0 = fastest / least compressed,
    /// 11 = slowest / tightest). Default is 4 — the speed/ratio sweet spot
    /// for per-request dynamic content. Quality 11 is 10-100× slower for
    /// roughly 5% additional savings; it's appropriate for pre-compressed
    /// static assets, not for per-request work.
    ///
    /// Values above 11 are clamped to 11. Named for the codec it controls: it
    /// has no effect on gzip (which uses `flate2`'s default level, 6); a
    /// `gzip_level(_)` knob can be added alongside if/when needed.
    pub fn brotli_quality(mut self, q: u32) -> Self {
        self.brotli_quality = q.min(11);
        self
    }

    // -------- internal: used by `Server` --------

    /// Compress `data` if the negotiated encoding, the body type, and the body
    /// size all warrant it; otherwise return it unchanged. The returned reply
    /// carries `Content-Encoding` iff the body was actually encoded.
    pub(crate) fn compress_reply(
        &self,
        data: ReplyData,
        accept_encoding: Option<&str>,
    ) -> ReplyData {
        // Honor `Cache-Control: no-transform` — RFC 7234 §5.2.1.6 / RFC
        // 9111 §5.2.2.6: an intermediary (which we are, when we encode)
        // MUST NOT transform the payload. Common motivations: signed
        // payloads, content-addressed responses, anything where byte-exact
        // transit matters. Handlers opt in by stamping the header on a
        // `Rich` reply (via the builder or `ReplyData::add_header`).
        if let ReplyData::Rich(spec) = &data
            && spec.headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("cache-control")
                    && v.split(',')
                        .any(|t| t.trim().eq_ignore_ascii_case("no-transform"))
            })
        {
            return data;
        }
        // A part of a body is the bytes `Content-Range` names of it. Encoded, they
        // would be the bytes of another (RFC 9110 §14.4).
        if data.header("content-range").is_some() {
            return data;
        }

        let enc = match negotiate(accept_encoding, self.prefer_brotli) {
            Encoding::Identity => return data,
            other => other,
        };
        let streams = data.header("content-type").is_some_and(streams_compressed);
        match data {
            // A handler that built its own `ReplySpec`: compress the payload
            // in place, keeping the status/headers — unless it already set a
            // `Content-Encoding` (don't double-encode).
            ReplyData::Rich(mut spec) => {
                if spec
                    .headers
                    .keys()
                    .any(|k| k.eq_ignore_ascii_case("content-encoding"))
                {
                    return ReplyData::Rich(spec);
                }
                let inner = std::mem::replace(&mut spec.payload, ReplyData::Empty);
                let (payload, encoded_as) = match inner {
                    ReplyData::Stream(body) if streams => {
                        let body = Compressed {
                            body,
                            enc,
                            brotli_quality: self.brotli_quality,
                            encoder: None,
                            chunk: Bytes::new(),
                            held: false,
                            unflushed: 0,
                            over: false,
                        };
                        (ReplyData::Stream(Box::pin(body)), enc.name())
                    }
                    other => self.compress_payload(other, enc),
                };
                spec.payload = payload;
                if let Some(name) = encoded_as {
                    // The length a handler gave is the unencoded one.
                    spec.headers
                        .retain(|k, _| !k.eq_ignore_ascii_case("content-length"));
                    spec.headers
                        .insert("content-encoding".to_string(), name.to_string());
                }
                ReplyData::Rich(spec)
            }
            other => match self.compress_payload(other, enc) {
                (payload, Some(name)) => ReplyData::Rich(Box::new(ReplySpec {
                    payload,
                    status: None,
                    headers: HashMap::from([("content-encoding".to_string(), name.to_string())]),
                })),
                (payload, None) => payload,
            },
        }
    }

    /// Compress a single buffered payload. Returns the (possibly transformed)
    /// payload and the encoding name to advertise — `None` means "not encoded"
    /// (the payload may still have changed shape, e.g. `Json` → buffered `Bytes`,
    /// but it's wire-identical). `Empty` and a nested `Rich` pass through, and so
    /// does a stream, which only its reply's headers can say the type of.
    fn compress_payload(
        &self,
        payload: ReplyData,
        enc: Encoding,
    ) -> (ReplyData, Option<&'static str>) {
        let Some(name) = enc.name() else {
            return (payload, None);
        };
        match payload {
            ReplyData::Json(value) => {
                let bytes = match serde_json::to_vec(&value) {
                    Ok(b) => b,
                    // Let the finalizer surface the serialization failure.
                    Err(_) => return (ReplyData::Json(value), None),
                };
                let json: Cow<'static, str> = Cow::Borrowed("application/json");
                if bytes.len() < self.min_size {
                    return (
                        ReplyData::Bytes {
                            content_type: json,
                            data: bytes,
                        },
                        None,
                    );
                }
                match encode(enc, &bytes, self.brotli_quality) {
                    Some(out) if out.len() < bytes.len() => (
                        ReplyData::Bytes {
                            content_type: json,
                            data: out,
                        },
                        Some(name),
                    ),
                    _ => (
                        ReplyData::Bytes {
                            content_type: json,
                            data: bytes,
                        },
                        None,
                    ),
                }
            }
            ReplyData::Bytes { content_type, data } => {
                if data.len() < self.min_size || !is_compressible(&content_type) {
                    return (ReplyData::Bytes { content_type, data }, None);
                }
                match encode(enc, &data, self.brotli_quality) {
                    Some(out) if out.len() < data.len() => (
                        ReplyData::Bytes {
                            content_type,
                            data: out,
                        },
                        Some(name),
                    ),
                    _ => (ReplyData::Bytes { content_type, data }, None),
                }
            }
            other => (other, None),
        }
    }
}

/// Pick the response encoding from `Accept-Encoding`, per RFC 7231 §5.3.4.
///
/// Parses each token as `name(;q=value)?`. `q` defaults to `1.0`; `q=0` means
/// the encoding is explicitly disallowed. The `*` wildcard supplies a default
/// for any encoding not explicitly named. The highest non-zero `q` among the
/// encodings we support (`br`, `gzip`) wins; on a tie, `prefer_brotli` breaks
/// it. If all our supported encodings score 0 (`*;q=0` with no positive named
/// entries, etc.), we fall back to `identity` — i.e. send the body uncompressed
/// rather than 406.
fn negotiate(accept_encoding: Option<&str>, prefer_brotli: bool) -> Encoding {
    let Some(ae) = accept_encoding else {
        return Encoding::Identity;
    };

    let mut br_q: Option<f32> = None;
    let mut gzip_q: Option<f32> = None;
    let mut star_q: Option<f32> = None;

    for token in ae.split(',') {
        let mut parts = token.split(';');
        let name = parts.next().map(str::trim).unwrap_or("");
        // Per spec, `q=value` is the only widely-used parameter on
        // Accept-Encoding tokens; other parameters are extensions we ignore.
        let mut q: f32 = 1.0;
        for p in parts {
            let p = p.trim();
            if let Some(qs) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q="))
                && let Ok(v) = qs.parse::<f32>()
                && (0.0..=1.0).contains(&v)
            {
                q = v;
            }
        }
        match name.to_ascii_lowercase().as_str() {
            "br" => br_q = Some(q),
            "gzip" => gzip_q = Some(q),
            "*" => star_q = Some(q),
            // Other encodings (`deflate`, `compress`, `identity`, `x-gzip`, …)
            // we don't produce; record nothing.
            _ => {}
        }
    }

    // Apply the wildcard to encodings we support that weren't named explicitly.
    let br = br_q.or(star_q).unwrap_or(0.0);
    let gzip = gzip_q.or(star_q).unwrap_or(0.0);

    let br_ok = br > 0.0;
    let gzip_ok = gzip > 0.0;
    match (br_ok, gzip_ok) {
        (true, true) => {
            // Equal q → user has no preference between them; honour ours.
            // Otherwise the higher q wins, even if it conflicts with our
            // preference (the client's stated preference is the spec answer).
            if (br - gzip).abs() < f32::EPSILON {
                if prefer_brotli {
                    Encoding::Brotli
                } else {
                    Encoding::Gzip
                }
            } else if br > gzip {
                Encoding::Brotli
            } else {
                Encoding::Gzip
            }
        }
        (true, false) => Encoding::Brotli,
        (false, true) => Encoding::Gzip,
        (false, false) => Encoding::Identity,
    }
}

/// Whether a `Content-Type` is worth compressing — an allowlist of text-ish
/// types, so we never re-compress something already compressed (zip, images,
/// video, fonts, …).
fn is_compressible(content_type: &str) -> bool {
    let ct = media_type(content_type);
    ct.starts_with("text/")
        || ct == "application/json"
        || ct == "application/javascript"
        || ct == "application/manifest+json"
        || ct == "application/xml"
        || ct == "application/xhtml+xml"
        || ct == "application/rss+xml"
        || ct == "application/atom+xml"
        || ct == "application/wasm"
        || ct == "image/svg+xml"
        || ct.ends_with("+json")
        || ct.ends_with("+xml")
}

/// Whether a stream of this `Content-Type` is compressed as it is sent: every compressible type
/// but an event stream (module docs).
fn streams_compressed(content_type: &str) -> bool {
    is_compressible(content_type) && media_type(content_type) != "text/event-stream"
}

/// The type a `Content-Type` names, in lower case, without its parameters.
fn media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn encode(enc: Encoding, data: &[u8], brotli_quality: u32) -> Option<Vec<u8>> {
    match enc {
        Encoding::Gzip => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).ok()?;
            e.finish().ok()
        }
        Encoding::Brotli => {
            let mut out = Vec::new();
            {
                // (buffer_size, quality 0..=11, lgwin 10..=24). Quality
                // configurable via `CompressionLayer::brotli_quality`; default 4 is
                // the speed/ratio sweet spot for per-request dynamic content.
                let mut w =
                    brotli::CompressorWriter::new(&mut out, 4096, brotli_quality, BROTLI_WINDOW);
                w.write_all(data).ok()?;
            } // drop finalizes the stream and flushes into `out`
            Some(out)
        }
        Encoding::Identity => None,
    }
}

/// A streamed body, compressed as it is sent.
struct Compressed {
    body: BodyStream,
    enc: Encoding,
    brotli_quality: u32,
    /// Made for the first chunk.
    encoder: Option<Encoder>,
    /// What is left to compress of the chunk in hand.
    chunk: Bytes,
    /// Whether the encoder may be holding back some of what it was given.
    held: bool,
    /// How much the encoder was given since it last flushed.
    unflushed: usize,
    /// Whether the stream has ended or failed.
    over: bool,
}

/// A compressor that writes into a buffer of its own, taken from it as it fills.
enum Encoder {
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
    Brotli(Box<brotli::CompressorWriter<Vec<u8>>>),
}

impl Encoder {
    /// One for a stream whose first chunk is `first` bytes long. Brotli chooses by it how much to
    /// remember, as it would by the size of a whole body: it is slower without, and compresses less.
    /// It is told no more than [`STREAM_HINT_MAX`].
    fn new(enc: Encoding, brotli_quality: u32, first: usize) -> Self {
        match enc {
            Encoding::Brotli => {
                let params = brotli::enc::BrotliEncoderParams {
                    quality: brotli_quality as i32,
                    lgwin: BROTLI_STREAM_WINDOW as i32,
                    size_hint: first.min(STREAM_HINT_MAX),
                    ..Default::default()
                };
                let writer = brotli::CompressorWriter::with_params(Vec::new(), 4096, &params);
                Encoder::Brotli(Box::new(writer))
            }
            _ => Encoder::Gzip(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            )),
        }
    }

    /// `data`, compressed after all that came before it. Some of it may be held back.
    fn write(&mut self, data: &[u8]) -> io::Result<Vec<u8>> {
        match self {
            Encoder::Gzip(w) => w.write_all(data)?,
            Encoder::Brotli(w) => w.write_all(data)?,
        }
        Ok(self.take())
    }

    /// All that was held back, so what is out decodes to all that was given.
    fn flush(&mut self) -> io::Result<Vec<u8>> {
        match self {
            Encoder::Gzip(w) => w.flush()?,
            Encoder::Brotli(w) => w.flush()?,
        }
        Ok(self.take())
    }

    fn take(&mut self) -> Vec<u8> {
        std::mem::take(match self {
            Encoder::Gzip(w) => w.get_mut(),
            Encoder::Brotli(w) => w.get_mut(),
        })
    }

    /// The encoding's end, after whatever was held back.
    fn finish(self) -> io::Result<Vec<u8>> {
        match self {
            Encoder::Gzip(w) => w.finish(),
            Encoder::Brotli(w) => Ok(w.into_inner()),
        }
    }
}

impl Stream for Compressed {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let mut taken = 0;
        loop {
            if this.over {
                return Poll::Ready(None);
            }
            if taken >= STEP {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let new = |first| Encoder::new(this.enc, this.brotli_quality, first);
            let out = if !this.chunk.is_empty() {
                let encoder = this.encoder.get_or_insert_with(|| new(this.chunk.len()));
                this.held = true;
                let part = this.chunk.split_to(this.chunk.len().min(STEP));
                taken += part.len();
                this.unflushed += part.len();
                let out = encoder.write(&part);
                if this.unflushed < STEP {
                    out
                } else {
                    // Every `STEP` of it, as when the stream pauses.
                    this.held = false;
                    this.unflushed = 0;
                    out.and_then(|mut out| {
                        out.extend(encoder.flush()?);
                        Ok(out)
                    })
                }
            } else {
                match this.body.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Ok(chunk))) => {
                        this.chunk = chunk;
                        continue;
                    }
                    Poll::Ready(None) => {
                        this.over = true;
                        this.encoder.take().unwrap_or_else(|| new(0)).finish()
                    }
                    // The encoding is never ended, so what came before the failure does not
                    // pass for the whole.
                    Poll::Ready(Some(Err(e))) => Err(e),
                    Poll::Pending if this.held => {
                        this.held = false;
                        this.unflushed = 0;
                        this.encoder.as_mut().map_or(Ok(Vec::new()), Encoder::flush)
                    }
                    Poll::Pending => return Poll::Pending,
                }
            };
            match out {
                Ok(out) if out.is_empty() => continue,
                Ok(out) => return Poll::Ready(Some(Ok(Bytes::from(out)))),
                Err(e) => {
                    this.over = true;
                    return Poll::Ready(Some(Err(e)));
                }
            }
        }
    }
}

/// If `response` carries a `Content-Encoding` (i.e. we compressed), append
/// `Vary: Accept-Encoding` so caches key on it. Appended, not inserted, so an
/// existing `Vary` (e.g. `Origin` from CORS) is preserved.
pub(crate) fn tag_vary_if_encoded<B>(mut response: Response<B>) -> Response<B> {
    if response.headers().contains_key(header::CONTENT_ENCODING) {
        response
            .headers_mut()
            .append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn negotiate_picks_the_higher_q_when_client_states_a_preference() {
        // Explicit client preference wins over our prefer_brotli setting:
        // the spec says the highest non-zero q is the chosen encoding.
        assert_eq!(
            negotiate(Some("br;q=0.8, gzip;q=1.0"), true),
            Encoding::Gzip,
            "gzip has higher q; prefer_brotli is only a tie-breaker",
        );
        assert_eq!(
            negotiate(Some("br;q=1.0, gzip;q=0.5"), false),
            Encoding::Brotli,
            "br has higher q; prefer_brotli=false doesn't override it",
        );
    }

    #[test]
    fn negotiate_uses_prefer_brotli_only_on_a_tie() {
        // Equal q → server preference decides.
        assert_eq!(
            negotiate(Some("br;q=0.7, gzip;q=0.7"), true),
            Encoding::Brotli,
        );
        assert_eq!(
            negotiate(Some("br;q=0.7, gzip;q=0.7"), false),
            Encoding::Gzip,
        );
        // Default q (1.0) on both — same as the explicit-tie case.
        assert_eq!(negotiate(Some("gzip, deflate, br"), true), Encoding::Brotli);
        assert_eq!(negotiate(Some("gzip, deflate, br"), false), Encoding::Gzip);
    }

    #[test]
    fn negotiate_treats_q_zero_as_explicit_disallow() {
        // `br;q=0` → use gzip even though brotli is named.
        assert_eq!(negotiate(Some("br;q=0, gzip"), true), Encoding::Gzip);
        // Both disallowed → identity (we don't 406; we just send uncompressed).
        assert_eq!(
            negotiate(Some("br;q=0, gzip;q=0"), true),
            Encoding::Identity
        );
    }

    #[test]
    fn negotiate_wildcard_applies_to_unnamed_encodings() {
        assert_eq!(negotiate(Some("*"), true), Encoding::Brotli);
        assert_eq!(negotiate(Some("*;q=0.5"), true), Encoding::Brotli);
        // Wildcard disallows everything; nothing positive remains.
        assert_eq!(negotiate(Some("*;q=0"), true), Encoding::Identity);
        // Named gzip + wildcard → only named is positive; pick it.
        assert_eq!(negotiate(Some("gzip, *;q=0"), true), Encoding::Gzip);
        // Wildcard supplies fallback q for the not-named encoding.
        // Here gzip is named (q=1) and br falls back to the wildcard q=0.5.
        // Gzip wins on the higher q.
        assert_eq!(negotiate(Some("gzip, *;q=0.5"), true), Encoding::Gzip);
    }

    #[test]
    fn negotiate_handles_only_one_offered() {
        assert_eq!(negotiate(Some("gzip"), true), Encoding::Gzip);
        assert_eq!(negotiate(Some("br"), false), Encoding::Brotli);
    }

    #[test]
    fn negotiate_identity_only_means_no_encoding() {
        // `identity` is "send the body untouched." We don't compress.
        assert_eq!(negotiate(Some("identity"), true), Encoding::Identity);
    }

    #[test]
    fn negotiate_missing_header_means_no_compression() {
        // Per spec: a request with no Accept-Encoding header doesn't
        // forbid encodings, but conservatively we don't send a body the
        // client didn't ask for.
        assert_eq!(negotiate(None, true), Encoding::Identity);
    }

    #[test]
    fn negotiate_ignores_unknown_encodings() {
        // `deflate`, `compress`, `x-gzip` — we don't produce them, so they
        // contribute nothing; fall through to identity.
        assert_eq!(
            negotiate(Some("deflate, compress, x-gzip"), true),
            Encoding::Identity,
        );
    }

    #[test]
    fn negotiate_tolerates_whitespace_and_casing() {
        assert_eq!(
            negotiate(Some(" BR ; Q=0.9 , GZip ; q=0.5 "), true),
            Encoding::Brotli,
            "case-insensitive name + Q=; tolerated whitespace",
        );
    }

    #[test]
    fn negotiate_rejects_out_of_range_q_silently() {
        // RFC restricts q to [0, 1]. Out-of-range values are ignored
        // (fall back to default q=1.0 for the token).
        assert_eq!(negotiate(Some("br;q=2.0"), true), Encoding::Brotli);
        assert_eq!(negotiate(Some("br;q=-1"), true), Encoding::Brotli);
    }

    #[test]
    fn is_compressible_allowlist() {
        assert!(is_compressible("application/json"));
        assert!(is_compressible("application/vnd.api+json; charset=utf-8"));
        assert!(is_compressible("text/html"));
        assert!(is_compressible("image/svg+xml"));
        assert!(!is_compressible("image/png"));
        assert!(!is_compressible("application/zip"));
        assert!(!is_compressible("application/octet-stream"));
    }

    #[test]
    fn small_json_is_buffered_but_not_encoded() {
        let out = CompressionLayer::new()
            .compress_reply(ReplyData::Json(json!({"ok": true})), Some("br"));
        match out {
            ReplyData::Bytes { content_type, .. } => assert_eq!(content_type, "application/json"),
            other => panic!("expected buffered Bytes, got {other:?}"),
        }
    }

    #[test]
    fn large_json_is_brotli_encoded_and_smaller() {
        // A repetitive ~50 KiB JSON array — very compressible.
        let big = json!({ "rows": (0..2000).map(|i| json!({"id": i, "name": "User Name"})).collect::<Vec<_>>() });
        let original_len = serde_json::to_vec(&big).unwrap().len();
        assert!(original_len > 10_000);
        let out = CompressionLayer::new().compress_reply(ReplyData::Json(big), Some("br, gzip"));
        match out {
            ReplyData::Rich(spec) => {
                assert_eq!(
                    spec.headers.get("content-encoding").map(String::as_str),
                    Some("br")
                );
                match &spec.payload {
                    ReplyData::Bytes { data, .. } => assert!(data.len() < original_len / 2),
                    other => panic!("expected Bytes payload, got {other:?}"),
                }
            }
            other => panic!("expected Rich(compressed), got {other:?}"),
        }
    }

    #[test]
    fn no_accept_encoding_leaves_json_alone() {
        let out = CompressionLayer::new().compress_reply(ReplyData::Json(json!({"a": 1})), None);
        assert!(matches!(out, ReplyData::Json(_)));
    }

    #[test]
    fn does_not_double_encode_an_already_encoded_reply() {
        let big = json!({ "rows": (0..2000).map(|i| json!({"id": i})).collect::<Vec<_>>() });
        let pre = ReplyData::Rich(Box::new(ReplySpec {
            payload: ReplyData::Bytes {
                content_type: "application/json".into(),
                data: serde_json::to_vec(&big).unwrap(),
            },
            status: None,
            headers: HashMap::from([("content-encoding".to_string(), "gzip".to_string())]),
        }));
        let out = CompressionLayer::new().compress_reply(pre, Some("br"));
        match out {
            ReplyData::Rich(spec) => {
                assert_eq!(
                    spec.headers.get("content-encoding").map(String::as_str),
                    Some("gzip")
                ); // unchanged — not re-encoded as br
            }
            other => panic!("expected Rich, got {other:?}"),
        }
    }

    #[test]
    fn tag_vary_appends_only_when_content_encoding_present() {
        let with_ce = Response::builder()
            .header(header::CONTENT_ENCODING, "br")
            .body(())
            .unwrap();
        let tagged = tag_vary_if_encoded(with_ce);
        assert_eq!(
            tagged.headers().get(header::VARY).unwrap(),
            "Accept-Encoding"
        );

        let without = Response::builder().body(()).unwrap();
        let untagged = tag_vary_if_encoded(without);
        assert!(untagged.headers().get(header::VARY).is_none());
    }

    // ===== `Cache-Control: no-transform` =====

    fn big_compressible_rich(headers: HashMap<String, String>) -> ReplyData {
        // A ~50 KiB JSON payload that would absolutely get compressed if
        // the layer were running normally — use this to prove the
        // no-transform short-circuit really is bypassing it.
        let big = json!({ "rows": (0..2000).map(|i| json!({"id": i})).collect::<Vec<_>>() });
        ReplyData::Rich(Box::new(ReplySpec {
            payload: ReplyData::Json(big),
            status: None,
            headers,
        }))
    }

    #[test]
    fn no_transform_directive_skips_compression_entirely() {
        // Per RFC 7234 §5.2.1.6: `Cache-Control: no-transform` tells
        // intermediaries (including us) not to alter the payload.
        // A handler that sets it should get its body through untouched.
        let pre = big_compressible_rich(HashMap::from([(
            "Cache-Control".into(),
            "no-transform".into(),
        )]));
        let out = CompressionLayer::new().compress_reply(pre, Some("br, gzip"));
        // The reply is unchanged: still a Rich wrapping a Json payload,
        // no Content-Encoding stamped, no compression performed.
        match out {
            ReplyData::Rich(spec) => {
                assert!(
                    !spec
                        .headers
                        .keys()
                        .any(|k| k.eq_ignore_ascii_case("content-encoding")),
                    "no-transform forbids compression; no Content-Encoding should be set",
                );
                assert!(
                    matches!(spec.payload, ReplyData::Json(_)),
                    "payload should be untouched (still Json, not lifted to Bytes)",
                );
            }
            other => panic!("expected Rich passing through unchanged, got {other:?}"),
        }
    }

    #[test]
    fn no_transform_is_case_insensitive_and_robust_to_other_directives() {
        // The header name is matched case-insensitively, and the
        // directive list is parsed token-by-token so `no-cache, no-transform`
        // and `private, no-transform, max-age=0` all trigger it. The
        // directive name itself is also case-insensitive.
        for header_name in ["cache-control", "Cache-Control", "CACHE-CONTROL"] {
            for value in [
                "no-transform",
                "no-cache, no-transform",
                "private, no-transform, max-age=0",
                "  no-transform  ", // tolerated whitespace
                "no-cache, NO-TRANSFORM",
            ] {
                let pre =
                    big_compressible_rich(HashMap::from([(header_name.into(), value.into())]));
                let out = CompressionLayer::new().compress_reply(pre, Some("br"));
                match out {
                    ReplyData::Rich(spec) => assert!(
                        !spec
                            .headers
                            .keys()
                            .any(|k| k.eq_ignore_ascii_case("content-encoding")),
                        "no-transform should suppress compression for header `{header_name}: {value}`",
                    ),
                    other => panic!("expected Rich, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn other_cache_control_directives_do_not_disable_compression() {
        // `no-cache`, `no-store`, etc. say nothing about transformation.
        // The body should still be compressed.
        for value in ["no-cache", "no-store", "private", "max-age=0"] {
            let pre =
                big_compressible_rich(HashMap::from([("Cache-Control".into(), value.into())]));
            let out = CompressionLayer::new().compress_reply(pre, Some("br"));
            match out {
                ReplyData::Rich(spec) => assert_eq!(
                    spec.headers.get("content-encoding").map(String::as_str),
                    Some("br"),
                    "compression should still run for header `Cache-Control: {value}`",
                ),
                other => panic!("expected Rich, got {other:?}"),
            }
        }
    }

    #[test]
    fn no_transform_only_applies_to_rich_replies() {
        // A bare `ReplyData::Json` can't carry headers, so it goes
        // through the normal compression path. The no-transform check is
        // a `Rich`-only short-circuit. (The handler that wants
        // no-transform builds a Rich; everyone else gets the default.)
        let big = json!({ "rows": (0..2000).map(|i| json!({"id": i})).collect::<Vec<_>>() });
        let out = CompressionLayer::new().compress_reply(ReplyData::Json(big), Some("br"));
        match out {
            ReplyData::Rich(spec) => {
                assert_eq!(
                    spec.headers.get("content-encoding").map(String::as_str),
                    Some("br"),
                );
            }
            other => panic!("expected Rich (compressed), got {other:?}"),
        }
    }

    #[test]
    fn a_part_of_a_body_is_never_compressed() {
        // The bytes are those `Content-Range` names. Compressed, they would be others.
        let part = || actus_reply::bytes("text/plain", vec![b'a'; 5000]);
        let reply = actus_reply::build_reply()
            .status(http::StatusCode::PARTIAL_CONTENT)
            .header("Content-Range", "bytes 0-4999/10000")
            .body(part())
            .done();
        let out = CompressionLayer::new().compress_reply(reply, Some("br, gzip"));
        assert_eq!(out.header("content-encoding"), None);
        let ReplyData::Rich(spec) = out else {
            panic!("expected Rich, got {out:?}")
        };
        assert_eq!(spec.payload, part());
    }

    // ===== streamed bodies =====

    use futures_util::StreamExt;
    use std::io::Read;

    /// A reply streaming `chunks`, the source pausing before each.
    fn streamed(headers: &[(&str, &str)], chunks: Vec<io::Result<Bytes>>) -> ReplyData {
        let mut reply = actus_reply::build_reply();
        for (name, value) in headers {
            reply = reply.header(*name, *value);
        }
        let paused = futures_util::stream::iter(chunks).then(|chunk| async move {
            tokio::task::yield_now().await;
            chunk
        });
        reply.body(actus_reply::stream(paused)).done()
    }

    /// Text that is not one repetition, so a compressor has something to hold back.
    fn text(len: usize) -> Bytes {
        let mut n = 7u32;
        let words = std::iter::repeat_with(|| {
            n = n.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            format!("{} ", n >> 12)
        });
        let mut out: String = words.take(len / 6 + 1).collect();
        out.truncate(len);
        Bytes::from(out)
    }

    /// The pieces a streamed reply sends, and whether it failed.
    async fn sent(reply: ReplyData) -> (Vec<Bytes>, bool) {
        let ReplyData::Rich(spec) = reply else {
            panic!("expected Rich, got {reply:?}")
        };
        let ReplyData::Stream(mut body) = spec.payload else {
            panic!("expected a stream, got {:?}", spec.payload)
        };
        let mut pieces = Vec::new();
        while let Some(piece) = body.next().await {
            match piece {
                Ok(piece) => pieces.push(piece),
                Err(_) => {
                    assert!(body.next().await.is_none(), "nothing follows a failure");
                    return (pieces, true);
                }
            }
        }
        (pieces, false)
    }

    /// What `pieces` decode to, and whether they are a whole encoding.
    fn decoded(encoding: &str, pieces: &[Bytes]) -> (Vec<u8>, bool) {
        let coded = pieces.concat();
        let mut out = Vec::new();
        let read = match encoding {
            "br" => brotli::Decompressor::new(coded.as_slice(), 4096).read_to_end(&mut out),
            _ => flate2::read::GzDecoder::new(coded.as_slice()).read_to_end(&mut out),
        };
        (out, read.is_ok())
    }

    #[tokio::test]
    async fn a_stream_is_compressed_as_it_is_sent() {
        for encoding in ["br", "gzip"] {
            // One chunk is more than is compressed at a time, and one is empty.
            let chunks = [text(100), Bytes::new(), text(5 * STEP + 1), text(3)];
            let reply = streamed(
                &[
                    ("Content-Type", "application/json"),
                    ("Content-Length", "327784"),
                ],
                chunks.iter().cloned().map(Ok).collect(),
            );
            let out = CompressionLayer::new().compress_reply(reply, Some(encoding));
            assert_eq!(out.header("content-encoding"), Some(encoding));
            assert_eq!(out.header("content-length"), None, "it was the plain one's");
            let (pieces, failed) = sent(out).await;
            assert!(!failed);
            assert!(pieces.len() >= 3, "a piece for each that has anything");
            let whole = chunks.concat();
            assert!(pieces.concat().len() < whole.len());
            assert_eq!(decoded(encoding, &pieces), (whole, true), "{encoding}");
        }
    }

    #[test]
    fn a_long_stream_does_not_hold_the_task_that_sends_it() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        struct Woken(AtomicUsize);
        impl std::task::Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Relaxed);
            }
        }

        const STEPS: usize = 12;
        for encoding in ["br", "gzip"] {
            // Neither source ever pauses.
            for chunk in [STEPS * STEP, STEP / 4] {
                let chunks = std::iter::repeat_n(text(chunk), STEPS * STEP / chunk).map(Ok);
                let reply = actus_reply::build_reply()
                    .header("Content-Type", "text/plain")
                    .body(actus_reply::stream(futures_util::stream::iter(chunks)))
                    .done();
                let ReplyData::Rich(spec) =
                    CompressionLayer::new().compress_reply(reply, Some(encoding))
                else {
                    panic!("expected Rich")
                };
                let ReplyData::Stream(mut body) = spec.payload else {
                    panic!("expected a stream, got {:?}", spec.payload)
                };
                let woken = Arc::new(Woken(AtomicUsize::new(0)));
                let waker = woken.clone().into();
                let cx = &mut Context::from_waker(&waker);
                let (mut polls, mut let_go) = (0, 0);
                loop {
                    polls += 1;
                    match body.as_mut().poll_next(cx) {
                        Poll::Ready(Some(piece)) => drop(piece.unwrap()),
                        Poll::Ready(None) => break,
                        Poll::Pending => let_go += 1,
                    }
                }
                assert!(polls > STEPS, "{encoding}: {polls} polls");
                assert_eq!(woken.0.load(Relaxed), let_go, "and is asked for again");
            }
        }
    }

    #[tokio::test]
    async fn an_empty_stream_is_an_empty_encoding() {
        for encoding in ["br", "gzip"] {
            for chunks in [vec![], vec![Ok(Bytes::new())]] {
                let reply = streamed(&[("Content-Type", "text/plain")], chunks);
                let out = CompressionLayer::new().compress_reply(reply, Some(encoding));
                let (pieces, failed) = sent(out).await;
                assert_eq!(decoded(encoding, &pieces), (vec![], true), "{encoding}");
                assert!(!failed);
            }
        }
    }

    /// Chunks that come one after the other with no pause are compressed together: flushed one by
    /// one, small ones would not shrink at all.
    #[tokio::test]
    async fn chunks_that_come_together_are_compressed_together() {
        for encoding in ["br", "gzip"] {
            let line = Bytes::from_static(b"{\"line\":1}\n");
            let lines = std::iter::repeat_n(line.clone(), 10_000);
            let body = actus_reply::stream(futures_util::stream::iter(lines.map(Ok)));
            let reply = actus_reply::build_reply()
                .header("Content-Type", "application/json")
                .body(body)
                .done();
            let out = CompressionLayer::new().compress_reply(reply, Some(encoding));
            let (pieces, _) = sent(out).await;
            assert!(pieces.concat().len() < 2000, "{encoding}");
            assert_eq!(
                decoded(encoding, &pieces),
                (line.repeat(10_000), true),
                "{encoding}"
            );
        }
    }

    #[test]
    fn a_client_can_read_all_that_was_given_whenever_the_stream_pauses() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        for encoding in ["br", "gzip"] {
            let chunks = [text(20), text(3000), text(1)];
            // The stream gives as many chunks as it is let, and waits.
            let (source, mut given) = (chunks.clone(), 0);
            let allowed = Arc::new(AtomicUsize::new(0));
            let limit = allowed.clone();
            let source = futures_util::stream::poll_fn(move |_| match source.get(given) {
                None => Poll::Ready(None),
                Some(_) if given == limit.load(Relaxed) => Poll::Pending,
                Some(chunk) => {
                    given += 1;
                    Poll::Ready(Some(Ok(chunk.clone())))
                }
            });
            let reply = actus_reply::build_reply()
                .header("Content-Type", "text/plain")
                .body(actus_reply::stream(source))
                .done();
            let ReplyData::Rich(spec) =
                CompressionLayer::new().compress_reply(reply, Some(encoding))
            else {
                panic!("expected Rich")
            };
            let ReplyData::Stream(mut body) = spec.payload else {
                panic!("expected a stream, got {:?}", spec.payload)
            };
            let cx = &mut Context::from_waker(std::task::Waker::noop());
            let mut pieces = Vec::new();
            loop {
                match body.as_mut().poll_next(cx) {
                    Poll::Ready(Some(piece)) => pieces.push(piece.unwrap()),
                    Poll::Ready(None) => break,
                    Poll::Pending => {
                        let given = allowed.fetch_add(1, Relaxed);
                        let (read, _) = decoded(encoding, &pieces);
                        assert_eq!(read, chunks[..given].concat(), "{encoding}");
                    }
                }
            }
            assert_eq!(allowed.load(Relaxed), chunks.len(), "{encoding}");
            assert_eq!(decoded(encoding, &pieces), (chunks.concat(), true));
        }
    }

    /// A stream that never pauses is still sent every `STEP` of it, so a client never waits for
    /// more, and brotli does not keep megabytes for a block it has not ended.
    #[test]
    fn a_stream_that_never_pauses_is_sent_every_step() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

        for encoding in ["br", "gzip"] {
            let (chunk, chunks) = (text(STEP / 4), 40);
            let given = Arc::new(AtomicUsize::new(0));
            let counted = given.clone();
            let source = futures_util::stream::iter(std::iter::repeat_n(chunk.clone(), chunks))
                .map(move |chunk| {
                    counted.fetch_add(chunk.len(), Relaxed);
                    Ok(chunk)
                });
            let reply = actus_reply::build_reply()
                .header("Content-Type", "text/plain")
                .body(actus_reply::stream(source))
                .done();
            let ReplyData::Rich(spec) =
                CompressionLayer::new().compress_reply(reply, Some(encoding))
            else {
                panic!("expected Rich")
            };
            let ReplyData::Stream(mut body) = spec.payload else {
                panic!("expected a stream, got {:?}", spec.payload)
            };
            let cx = &mut Context::from_waker(std::task::Waker::noop());
            let mut pieces = Vec::new();
            loop {
                match body.as_mut().poll_next(cx) {
                    Poll::Ready(Some(piece)) => {
                        pieces.push(piece.unwrap());
                        // Held back: at most what it had since it last flushed, and the chunk in hand.
                        let (read, _) = decoded(encoding, &pieces);
                        let held = given.load(Relaxed) - read.len();
                        assert!(held < STEP + chunk.len(), "{encoding}: {held} held back");
                    }
                    Poll::Ready(None) => break,
                    Poll::Pending => {}
                }
            }
            assert!(
                pieces.len() > chunks * chunk.len() / STEP,
                "{encoding}: {}",
                pieces.len()
            );
            assert_eq!(decoded(encoding, &pieces), (chunk.repeat(chunks), true));
        }
    }

    #[tokio::test]
    async fn a_stream_that_fails_does_not_pass_for_a_whole_one() {
        for encoding in ["br", "gzip"] {
            let lost = Err(io::Error::other("the source is gone"));
            let reply = streamed(
                &[("Content-Type", "application/json")],
                vec![Ok(text(500)), lost, Ok(text(500))],
            );
            let out = CompressionLayer::new().compress_reply(reply, Some(encoding));
            let (pieces, failed) = sent(out).await;
            assert!(failed, "{encoding}");
            assert_eq!(decoded(encoding, &pieces), (text(500).to_vec(), false));
        }
    }

    #[tokio::test]
    async fn a_stream_is_left_alone_unless_its_type_is_compressible() {
        let left_alone: [&[(&str, &str)]; 7] = [
            &[],
            &[("X-Other", "1")],
            &[("Content-Type", "image/png")],
            &[("Content-Type", "Text/Event-Stream; charset=utf-8")],
            &[("Content-Type", "text/plain"), ("Content-Encoding", "zstd")],
            &[
                ("Content-Type", "text/plain"),
                ("Cache-Control", "no-transform"),
            ],
            &[
                ("Content-Type", "text/plain"),
                ("Content-Range", "bytes 0-499/1000"),
            ],
        ];
        for headers in left_alone {
            let reply = streamed(headers, vec![Ok(text(500))]);
            let before = reply.header("content-encoding").map(str::to_string);
            let out = CompressionLayer::new().compress_reply(reply, Some("br, gzip"));
            assert_eq!(out.header("content-encoding"), before.as_deref());
            assert_eq!(sent(out).await, (vec![text(500)], false), "{headers:?}");
        }
    }

    // ===== `brotli_quality()` =====

    #[test]
    fn quality_setting_changes_brotli_output() {
        // Quality 0 and quality 11 should produce different outputs for
        // the same input — we don't assert specific sizes (brotli can
        // surprise), only that the *result differs*, which proves the
        // setting is plumbed through to the encoder.
        let payload = json!({ "rows": (0..2000).map(|i| json!({"id": i})).collect::<Vec<_>>() });
        let bytes = serde_json::to_vec(&payload).unwrap();
        let fast = encode(Encoding::Brotli, &bytes, 0).unwrap();
        let best = encode(Encoding::Brotli, &bytes, 11).unwrap();
        assert_ne!(
            fast, best,
            "quality 0 and quality 11 should produce different brotli outputs",
        );
        // Quality 11 is at least as tight as quality 0 (usually tighter).
        assert!(best.len() <= fast.len());
    }

    #[test]
    fn quality_clamps_to_eleven() {
        // Out-of-range values are clamped, not rejected — config-file
        // ergonomics. A caller passing `brotli_quality(99)` gets quality 11.
        let layer = CompressionLayer::new().brotli_quality(99);
        // Internal state check: we made the field private, so use the
        // observable behavior — encoding a body should succeed (it would
        // panic in brotli with an out-of-range quality otherwise).
        let payload = json!({"x": "y".repeat(2000)});
        let out = layer.compress_reply(ReplyData::Json(payload), Some("br"));
        assert!(matches!(out, ReplyData::Rich(_)));
    }
}
