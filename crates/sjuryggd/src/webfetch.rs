//! The HTTP client of web casts (REQ-WEB-010, REQ-WEB-011, REQ-WEB-012, REQ-WEB-020, REQ-WEB-030). Only this module
//! opens a connection to a web server. For each request and each redirect it resolves the host, checks each address,
//! and connects to an address that it checked. It follows at most [`MAX_REDIRECTS`] redirects itself. It sends the
//! headers of the caller only to the origin of the video. TLS checks the chain and the name against the system
//! roots; nothing switches that off.

use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hyper::body::Incoming;
use hyper::header::{HOST, HeaderValue, LOCATION, RANGE};
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use sjurygg_core::device::{LocalNet, in_net};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto::ring};

use crate::weburl::{WebItem, WebUrl, check_url};

/// REQ-WEB-011: a sixth redirect fails.
pub const MAX_REDIRECTS: usize = 5;
/// The time limit of one request with its redirects: the connects, the TLS handshakes and the response heads.
const HEAD_LIMIT: Duration = Duration::from_secs(20);
/// The most time for one connect. The next checked address gets its own time, in the limit of the request.
const CONNECT_LIMIT: Duration = Duration::from_secs(5);

/// Why a fetch failed. The text never holds a URL, a path or a header value.
#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    /// The address check (REQ-WEB-011, REQ-WEB-020) or the URL check of a redirect.
    #[error("refused: {0}")]
    Refused(&'static str),
    #[error("more than {MAX_REDIRECTS} redirects")]
    TooManyRedirects,
    /// REQ-WEB-012.
    #[error("TLS: {0}")]
    Tls(&'static str),
    #[error("connection: {0}")]
    Io(#[from] io::Error),
    #[error("HTTP: {0}")]
    Http(#[from] hyper::Error),
    #[error("no answer within {} s", HEAD_LIMIT.as_secs())]
    Timeout,
}

/// The kind of a failed TLS handshake as fixed text. The text of rustls can hold the host and the names of the
/// certificate (NotValidForNameContext), and so it never goes to the log.
fn tls_kind(e: &io::Error) -> &'static str {
    use tokio_rustls::rustls::{CertificateError as C, Error as E};
    match e.get_ref().and_then(|i| i.downcast_ref::<E>()) {
        Some(E::InvalidCertificate(C::NotValidForName | C::NotValidForNameContext { .. })) => {
            "the certificate is not for this name"
        }
        Some(E::InvalidCertificate(C::UnknownIssuer)) => "the certificate has an unknown issuer",
        Some(E::InvalidCertificate(C::Expired | C::ExpiredContext { .. })) => {
            "the certificate is expired"
        }
        Some(E::InvalidCertificate(_)) => "the certificate is not valid",
        Some(E::AlertReceived(_)) => "the server sent a TLS alert",
        Some(_) => "the TLS handshake failed",
        None => "the connection failed during the TLS handshake",
    }
}

impl FetchError {
    /// The kind of the error as fixed text: no address, no URL and no text of the web server.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Refused(r) => r,
            Self::TooManyRedirects => "the web server sent too many redirects",
            Self::Tls(r) => r,
            Self::Io(_) => "the connection to the web server failed",
            Self::Http(_) => "the HTTP answer of the web server is not valid",
            Self::Timeout => "the web server did not answer in time",
        }
    }
}

/// What an address is for REQ-WEB-011 and REQ-WEB-020.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Public,
    /// A home network: allowed only from a page on a home network, and from a redirect or a playlist of a server on a
    /// home network (REQ-WEB-020).
    Private,
    /// Never: loopback, link-local, unspecified, multicast, broadcast, reserved.
    Refused,
}

/// The addresses and subnets of all interfaces of this PC.
pub fn local_nets() -> io::Result<Vec<LocalNet>> {
    Ok(if_addrs::get_if_addrs()?
        .into_iter()
        .map(|i| match i.addr {
            if_addrs::IfAddr::V4(a) => (IpAddr::V4(a.ip), a.prefixlen),
            if_addrs::IfAddr::V6(a) => (IpAddr::V6(a.ip), a.prefixlen),
        })
        .collect())
}

/// [`classify`] with the result of [`local_nets`]. Without the list, an address of this PC looks public: each
/// address is refused. The warning comes one time for each daemon run.
fn classify_with(ip: IpAddr, local: io::Result<Vec<LocalNet>>) -> Class {
    match local {
        Ok(l) => classify(ip, &l),
        Err(e) => {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!("web fetch: refused, the network interfaces are not readable: {e}");
            }
            Class::Refused
        }
    }
}

/// The IPv6 prefix that an internet provider usually gives to a home.
/// ponytail: the size is a guess in both directions. A provider can give a /48: home devices outside the /56 count as
/// public. A provider can give a /60 or a /64, or a VPN has one pool for its users: hosts of other people in the /56 count
/// as private, so a public page cannot use them, and a page on a private address can.
const HOME_PREFIX: u8 = 56;

/// The class of `ip`. `local`: the addresses and subnets of the interfaces of this PC ([`local_nets`]).
/// An address of this PC is refused, like loopback. An address in the subnet of an interface is private, also when
/// it is a global address: on a dual-stack home network the router and the NAS have global IPv6 addresses. A global
/// IPv6 address in the [`HOME_PREFIX`] of a global IPv6 address of this PC is private too: the interface prefix can be
/// smaller than the home network (/128 from DHCPv6, or one /64 for each part of the network).
/// An IPv4-mapped, NAT64 or 6to4 IPv6 address has the class of its IPv4 address. The interfaces are compared with
/// both forms, because an interface can have a 6to4 address.
pub fn classify(ip: IpAddr, local: &[LocalNet]) -> Class {
    // An address with the same first 56 bits is global unicast (2000::/3) too.
    let global_v6 = matches!(ip, IpAddr::V6(v6) if v6.segments()[0] & 0xe000 == 0x2000);
    let base = classify_global(ip);
    let v4 = match ip {
        IpAddr::V6(v6) => embedded_v4(v6).map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    };
    if base == Class::Refused || local.iter().any(|&(a, _)| a == ip || a == v4) {
        Class::Refused
    } else if local
        .iter()
        .any(|&n| n.1 > 0 && (in_net(ip, n) || in_net(v4, n)))
        || global_v6 && local.iter().any(|&(a, _)| in_net(ip, (a, HOME_PREFIX)))
    {
        // A prefix of 0 is not a subnet: it would make each address private.
        Class::Private
    } else {
        base
    }
}

/// The class of `ip` from its value only.
fn classify_global(ip: IpAddr) -> Class {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = embedded_v4(v6) {
                return classify_v4(v4);
            }
            let s = v6.segments();
            if v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (s[0] & 0xffc0) == 0xfe80
                // Teredo 2001::/32 tunnels to an IPv4 address that the daemon does not check, and the
                // documentation block 3fff::/20.
                || (s[0] == 0x2001 && s[1] == 0)
                || (s[0] == 0x3fff && s[1] & 0xf000 == 0)
            {
                Class::Refused
            } else if (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfec0 {
                // Unique local fc00::/7, and the old site-local fec0::/10.
                Class::Private
            } else if (s[0] & 0xe000) == 0x2000 && !(s[0] == 0x2001 && s[1] == 0x0db8) {
                // Global unicast 2000::/3, without the documentation block 2001:db8::/32.
                Class::Public
            } else {
                Class::Refused
            }
        }
    }
}

fn classify_v4(ip: Ipv4Addr) -> Class {
    let [a, b, c, _] = ip.octets();
    let refused = a == 0
        || a == 127
        || (a == 169 && b == 254)
        || a >= 224
        // IETF protocol assignments, the documentation blocks and the benchmark block.
        || (a == 192 && b == 0 && (c == 0 || c == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        // The old 6to4 relay anycast block.
        || (a == 192 && b == 88 && c == 99);
    let private = a == 10
        || (a == 172 && (16..32).contains(&b))
        || (a == 192 && b == 168)
        || (a == 100 && (64..128).contains(&b));
    if refused {
        Class::Refused
    } else if private {
        Class::Private
    } else {
        Class::Public
    }
}

/// The IPv4 address in `::ffff:a.b.c.d`, `64:ff9b::a.b.c.d` and `2002:aabb:ccdd::/48`.
fn embedded_v4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let s = v6.segments();
    let pair = |h: u16, l: u16| Ipv4Addr::from((u32::from(h) << 16) | u32::from(l));
    if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
        return Some(pair(s[6], s[7]));
    }
    if s[0] == 0x2002 {
        return Some(pair(s[1], s[2]));
    }
    None
}

/// The resolver. Production: the system resolver. Tests give fixed answers.
pub trait Resolve: Send + Sync {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>>;
}

struct System;

impl Resolve for System {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        Box::pin(async move { Ok(tokio::net::lookup_host((host, port)).await?.collect()) })
    }
}

/// The client of the daemon, made at the first web cast. An error (no root certificates) is not kept: the next
/// cast tries again.
pub fn shared() -> io::Result<Arc<Fetcher>> {
    static ONE: std::sync::Mutex<Option<Arc<Fetcher>>> = std::sync::Mutex::new(None);
    let mut one = ONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(f) = one.as_ref() {
        return Ok(f.clone());
    }
    let f = Arc::new(Fetcher::new()?);
    *one = Some(f.clone());
    Ok(f)
}

/// The client. One for the daemon; it holds no connection and no header between requests.
pub struct Fetcher {
    tls: TlsConnector,
    resolve: Arc<dyn Resolve>,
    /// Tests only: the classes of the local test servers. Production code cannot set it.
    #[cfg(test)]
    fixed: Vec<(SocketAddr, Class)>,
}

impl Fetcher {
    /// The system root store (REQ-WEB-012) and the system resolver.
    pub fn new() -> io::Result<Self> {
        let mut roots = RootCertStore::empty();
        let found = rustls_native_certs::load_native_certs();
        let (added, _) = roots.add_parsable_certificates(found.certs);
        if added == 0 {
            return Err(io::Error::other("no TLS root certificates on this system"));
        }
        Self::with(roots, Arc::new(System))
    }

    fn with(roots: RootCertStore, resolve: Arc<dyn Resolve>) -> io::Result<Self> {
        // ponytail: rustls 0.23.48 deprecates the ring provider (no post-quantum key exchange).
        // The aws-lc-rs provider has it, but it needs cmake and a C toolchain. Before a move, make sure
        // that the Windows cross-build still works.
        #[allow(deprecated)]
        let config = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Fetcher {
            tls: TlsConnector::from(Arc::new(config)),
            resolve,
            #[cfg(test)]
            fixed: Vec::new(),
        })
    }

    fn class(&self, a: SocketAddr) -> Class {
        #[cfg(test)]
        if let Some((_, c)) = self.fixed.iter().find(|(f, _)| *f == a) {
            return *c;
        }
        // Read for each address: the interfaces of the PC change (Wi-Fi, VPN, a new IPv6 prefix).
        classify_with(a.ip(), local_nets())
    }

    /// REQ-WEB-020: the page is on a home network when its host is a private IP address, written as an address.
    /// No page, or a page with a host name, is public.
    pub fn page_is_private(&self, page: Option<&WebUrl>) -> bool {
        // The page host must be a literal private address.
        // A DNS answer is not used, because the DNS server of a hostile page can give a private address.
        page.and_then(|p| bare(&p.host).parse::<IpAddr>().ok().map(|ip| (ip, p.port)))
            .is_some_and(|(ip, port)| self.class(SocketAddr::new(ip, port)) == Class::Private)
    }

    /// A GET of `url` for the web item `item`, with `range` when given. `private`: a private address is allowed for
    /// `url`, from [`Self::page_is_private`] or from the get of the playlist that gave `url`.
    /// Follows redirects. A redirect keeps the right to a private address only when the server that sent it has a
    /// private address (REQ-WEB-020). Returns the response that is not a redirect, the URL that gave it, and the right
    /// of the URLs in its body: true when that server has a private address.
    pub async fn get(
        &self,
        item: &WebItem,
        url: &WebUrl,
        range: Option<&HeaderValue>,
        private: bool,
    ) -> Result<(Response<Incoming>, WebUrl, bool), FetchError> {
        // The limit is for the request with all its redirects.
        tokio::time::timeout(HEAD_LIMIT, async {
            let mut url = url.clone();
            let mut private = private;
            for _ in 0..=MAX_REDIRECTS {
                // An https item never gets an http request, also not after a redirect.
                if item.url.https && !url.https {
                    return Err(FetchError::Refused("http after https"));
                }
                let (r, class) = self.once(item, &url, range, private).await?;
                // The class of the address of the connection. It is private only when `private` was true.
                private = class == Class::Private;
                if !is_redirect(r.status()) {
                    return Ok((r, url, private));
                }
                let to = r
                    .headers()
                    .get(LOCATION)
                    .and_then(|l| l.to_str().ok())
                    .ok_or(FetchError::Refused("a redirect without a location"))?;
                url = check_url(&join(&url, to)).map_err(FetchError::Refused)?;
            }
            Err(FetchError::TooManyRedirects)
        })
        .await
        .map_err(|_| FetchError::Timeout)?
    }

    /// REQ-WEB-050: one POST of a form to a public host, without redirects, in the time limit of a request.
    /// Returns the status and at most `max` bytes of the body.
    pub async fn post_form(
        &self,
        url: &WebUrl,
        headers: &[(&'static str, &str)],
        form: String,
        max: usize,
    ) -> Result<(StatusCode, Vec<u8>), FetchError> {
        use http_body_util::BodyExt;
        tokio::time::timeout(HEAD_LIMIT, async {
            let mut req = Request::post(url.uri.path_and_query().map_or("/", |p| p.as_str()))
                .header(
                    HOST,
                    url.uri
                        .authority()
                        .map_or(url.host.as_str(), |a| a.as_str()),
                )
                .header("content-type", "application/x-www-form-urlencoded");
            for (n, v) in headers {
                req = req.header(*n, *v);
            }
            let req = req
                .body(http_body_util::Full::new(hyper::body::Bytes::from(form)))
                .map_err(|_| FetchError::Refused("the request does not build"))?;
            let (r, _) = self.exchange(url, false, req).await?;
            let status = r.status();
            let body = http_body_util::Limited::new(r.into_body(), max)
                .collect()
                .await
                .map_err(|_| FetchError::Refused("the answer is too long or broken"))?;
            Ok((status, body.to_bytes().to_vec()))
        })
        .await
        .map_err(|_| FetchError::Timeout)?
    }

    async fn once(
        &self,
        item: &WebItem,
        url: &WebUrl,
        range: Option<&HeaderValue>,
        private: bool,
    ) -> Result<(Response<Incoming>, Class), FetchError> {
        let mut req = Request::get(url.uri.path_and_query().map_or("/", |p| p.as_str()));
        let host = url
            .uri
            .authority()
            .map_or(url.host.as_str(), |a| a.as_str());
        req = req.header(HOST, host);
        // REQ-WEB-030: the headers only to the origin of the video (scheme, host and port).
        if same_origin(url, &item.url) {
            for (n, v) in &item.headers.0 {
                req = req.header(n, v);
            }
        }
        if let Some(r) = range {
            req = req.header(RANGE, r);
        }
        let req = req
            .body(http_body_util::Full::default())
            .map_err(|_| FetchError::Refused("the request does not build"))?;
        self.exchange(url, private, req).await
    }

    /// Connects to a checked address of the host of `url` and sends `req`. Returns the class of that address too.
    async fn exchange(
        &self,
        url: &WebUrl,
        private: bool,
        req: Request<Body>,
    ) -> Result<(Response<Incoming>, Class), FetchError> {
        let addrs = self.resolve.lookup(bare(&url.host), url.port).await?;
        let allowed = |c: Class| c == Class::Public || (private && c == Class::Private);
        // Connect to a checked address only: a second DNS answer has no effect. When a connect fails, the next
        // checked address is tried.
        let mut tcp = Err(FetchError::Refused(
            "the host has no address that may be used",
        ));
        for a in addrs {
            let class = self.class(a);
            if !allowed(class) {
                continue;
            }
            tcp = match tokio::time::timeout(CONNECT_LIMIT, TcpStream::connect(a)).await {
                Ok(r) => r.map(|t| (t, class)).map_err(FetchError::from),
                Err(_) => Err(FetchError::Timeout),
            };
            if tcp.is_ok() {
                break;
            }
        }
        let (tcp, class) = tcp?;
        let r = if url.https {
            let name = ServerName::try_from(bare(&url.host).to_owned())
                .map_err(|_| FetchError::Tls("not a valid server name"))?;
            let tls = self
                .tls
                .connect(name, tcp)
                .await
                .map_err(|e| FetchError::Tls(tls_kind(&e)))?;
            send(TokioIo::new(tls), req).await
        } else {
            send(TokioIo::new(tcp), req).await
        };
        Ok((r?, class))
    }
}

type Body = http_body_util::Full<hyper::body::Bytes>;

async fn send<T>(io: T, req: Request<Body>) -> Result<Response<Incoming>, FetchError>
where
    T: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (mut tx, conn) = hyper::client::conn::http1::handshake(io).await?;
    tokio::spawn(async move {
        let _ = conn.await;
    });
    Ok(tx.send_request(req).await?)
}

fn is_redirect(s: StatusCode) -> bool {
    matches!(s.as_u16(), 301 | 302 | 303 | 307 | 308)
}

/// Scheme, host and port (REQ-WEB-030).
pub fn same_origin(a: &WebUrl, b: &WebUrl) -> bool {
    (a.https, &a.host, a.port) == (b.https, &b.host, b.port)
}

/// The host without the brackets of an IPv6 address.
fn bare(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host)
}

/// The target URL of a reference (a `Location` value or a playlist URI) against `base`, per RFC 3986 §5.2.2:
/// merge the paths and remove the dot segments (§5.2.4). The fragment is removed. The caller must check the
/// result again (`check_url`).
pub fn join(base: &WebUrl, to: &str) -> String {
    let to = to.split('#').next().unwrap_or_default();
    // RFC 3986 §3.1: scheme = ALPHA *( ALPHA / DIGIT / "+" / "-" / "." ) ":".
    let (scheme, rest) = match to.split_once(':') {
        Some((s, r))
            if s.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b)) =>
        {
            (Some(s), r)
        }
        _ => (None, to),
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let (authority, path) = match rest.strip_prefix("//") {
        Some(r) => {
            let i = r.find('/').unwrap_or(r.len());
            (Some(&r[..i]), &r[i..])
        }
        None => (None, rest),
    };
    let base_path = base.uri.path();
    let base_authority = base.uri.authority().map(|a| a.as_str());
    let (authority, path, query) = if scheme.is_some() || authority.is_some() {
        (authority, remove_dots(path), query)
    } else if path.is_empty() {
        (
            base_authority,
            base_path.to_owned(),
            query.or(base.uri.query()),
        )
    } else if path.starts_with('/') {
        (base_authority, remove_dots(path), query)
    } else {
        // The path of an http(s) `Uri` starts with "/".
        let dir = &base_path[..base_path.rfind('/').map_or(0, |i| i + 1)];
        (base_authority, remove_dots(&format!("{dir}{path}")), query)
    };
    let scheme = scheme.unwrap_or(if base.https { "https" } else { "http" });
    let mut out = format!("{scheme}:");
    if let Some(a) = authority {
        out += "//";
        out += a;
    }
    out += &path;
    if let Some(q) = query {
        out += "?";
        out += q;
    }
    out
}

/// RFC 3986 §5.2.4. A `..` above the root stays at the root.
fn remove_dots(path: &str) -> String {
    let segs: Vec<&str> = path.split('/').collect();
    let mut out: Vec<&str> = Vec::with_capacity(segs.len());
    for (i, s) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        match *s {
            "." | ".." => {
                // Index 0 is the empty segment before the first "/" of an absolute path.
                if *s == ".." && out.len() > usize::from(path.starts_with('/')) {
                    out.pop();
                }
                if last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::weburl::check;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use zbus::{OwnedVariant, Variant};

    type R = Result<(), Box<dyn std::error::Error + Send + Sync>>;

    /// UT-WEB-011: the address classes, also for IPv4-mapped and other IPv6 forms of an IPv4 address.
    #[test]
    fn ut_web_011_classify() {
        let c = |s: &str| classify(s.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)), &[]);
        for s in [
            "127.0.0.1",
            "127.1.2.3",
            "0.0.0.0",
            "0.1.2.3",
            "169.254.169.254",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "198.18.0.1",
            "::1",
            "::",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "2002:7f00:1::",
            "2001:db8::1",
            "::127.0.0.1",
        ] {
            assert_eq!(c(s), Class::Refused, "{s}");
        }
        for s in [
            "172.20.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "100.64.0.1",
            "fd00::1",
            "fec0::1",
            "::ffff:192.168.0.1",
            "64:ff9b::c0a8:1",
            "2002:c0a8:1::",
        ] {
            assert_eq!(c(s), Class::Private, "{s}");
        }
        for s in [
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
        ] {
            assert_eq!(c(s), Class::Public, "{s}");
        }
    }

    /// UT-WEB-020: an address of this PC is refused, and an address in the subnet of an interface is private, also a
    /// global IPv6 address and a public IPv4 address. A global IPv6 address in the /56 of a global IPv6 address of this
    /// PC is private too, whatever the prefix of the interface is. Another global address stays public.
    #[test]
    fn ut_web_020_classify_local_subnets() {
        let ip = |s: &str| s.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let local = [
            (ip("2a01:4f8:1:2::10"), 64),
            (ip("81.2.69.10"), 24),
            (ip("192.168.1.5"), 24),
            (ip("2a01:4f8:9::1"), 0),
            // DHCPv6 gives an address with no subnet.
            (ip("2a02:810:0:4210::5"), 128),
        ];
        let c = |s: &str| classify(ip(s), &local);
        for s in [
            "2a01:4f8:1:2::10",
            "81.2.69.10",
            "::ffff:81.2.69.10",
            "192.168.1.5",
            "2a01:4f8:9::1",
            "127.0.0.1",
            "fe80::1",
        ] {
            assert_eq!(c(s), Class::Refused, "{s}");
        }
        for s in [
            "2a01:4f8:1:2::1",
            "2a01:4f8:1:2:ffff:ffff:ffff:ffff",
            "81.2.69.1",
            "::ffff:81.2.69.1",
            "192.168.1.1",
            "2a01:4f8:1:3::1",
            "2a01:4f8:1:ff::1",
            "2a02:810:0:4210::1",
            "2a02:810:0:4200::1",
            "2a02:810:0:42ff::1",
        ] {
            assert_eq!(c(s), Class::Private, "{s}");
        }
        for s in [
            "2a01:4f8:1:100::1",
            "2a02:810:0:4300::1",
            "2a02:810:0:41ff::1",
            "2606:4700::1111",
            "81.2.70.1",
            "8.8.8.8",
        ] {
            assert_eq!(c(s), Class::Public, "{s}");
        }
    }

    /// UT-WEB-020: a NAT64 or 6to4 address is compared with the interfaces as it is and as its IPv4 address.
    #[test]
    fn ut_web_020_classify_embedded_ipv4_on_an_interface() {
        let ip = |s: &str| s.parse().unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        let local = [
            (ip("2002:5102:450a::1"), 64),
            (ip("64:ff9b::808:808"), 120),
            (ip("9.9.9.9"), 24),
        ];
        for (s, want) in [
            ("2002:5102:450a::1", Class::Refused),
            ("2002:5102:450a::2", Class::Private),
            ("2002:5102:450a:1::1", Class::Private),
            ("2002:5102:450a:100::1", Class::Public),
            ("64:ff9b::808:808", Class::Refused),
            ("64:ff9b::808:809", Class::Private),
            ("64:ff9b::101:101", Class::Public),
            // The IPv4 address in it is an address of this PC, or in its subnet.
            ("2002:909:909::5", Class::Refused),
            ("2002:909:901::5", Class::Private),
            ("64:ff9b::909:909", Class::Refused),
            ("64:ff9b::909:901", Class::Private),
        ] {
            assert_eq!(classify(ip(s), &local), want, "{s}");
        }
    }

    /// Without the interface list, no address passes: an address of this PC is not known.
    #[test]
    fn ut_web_020_no_interface_list_refuses() {
        let ip = IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8));
        assert_eq!(classify_with(ip, Ok(Vec::new())), Class::Public);
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(classify_with(ip, Err(e)), Class::Refused);
    }

    #[test]
    fn join_location() {
        let base = check_url("https://a.b:8443/x/y/v.m3u8?q=1").unwrap_or_else(|e| panic!("{e}"));
        for (to, want) in [
            ("http://c.d/z", "http://c.d/z"),
            ("//c.d/z", "https://c.d/z"),
            ("/z", "https://a.b:8443/z"),
            ("s1.ts", "https://a.b:8443/x/y/s1.ts"),
            ("ftp://c.d/z", "ftp://c.d/z"),
            ("?r=2", "https://a.b:8443/x/y/v.m3u8?r=2"),
            ("../../../../z.ts?t=1", "https://a.b:8443/z.ts?t=1"),
            ("https://c.d/a/../b/./c", "https://c.d/b/c"),
            ("//c.d/a/../b", "https://c.d/b"),
        ] {
            assert_eq!(join(&base, to), want, "{to}");
        }
    }

    /// RFC 3986 §5.4: the normal and abnormal examples. The fragment is removed.
    #[test]
    fn join_rfc3986() {
        let base = check_url("http://a/b/c/d;p?q").unwrap_or_else(|e| panic!("{e}"));
        for (to, want) in [
            ("g:h", "g:h"),
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q"),
            ("g#s", "http://a/b/c/g"),
            ("g?y#s", "http://a/b/c/g?y"),
            (";x", "http://a/b/c/;x"),
            ("g;x", "http://a/b/c/g;x"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("../../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g?y/../x", "http://a/b/c/g?y/../x"),
            ("http:g", "http:g"),
        ] {
            assert_eq!(join(&base, to), want, "{to}");
        }
    }

    /// The Vimeo shape: an EXT-X-MAP URI that goes up five folders. The result passes `check_url` again, and a
    /// reference to a bad port or to a non-http scheme is refused after the join.
    #[test]
    fn join_vimeo_and_check() {
        let base = check_url(
            "https://vod.example/exp=1~hmac=ab/c1/sep/video/v1,v2/av/primary/p.m3u8?pathsig=x",
        )
        .unwrap_or_else(|e| panic!("{e}"));
        let to = "../../../../../remux/avf/v1/seg-1.mp4?pathsig=y";
        let want = "https://vod.example/exp=1~hmac=ab/c1/remux/avf/v1/seg-1.mp4?pathsig=y";
        assert_eq!(join(&base, to), want);
        assert!(check_url(&join(&base, to)).is_ok());
        assert!(check_url(&join(&base, "//vod.example:25/a")).is_err());
        assert!(check_url(&join(&base, "file:///etc/passwd")).is_err());
        assert!(check_url(&join(&base, "//u@vod.example/a")).is_err());
    }

    /// Fixed answers by host name. Each lookup takes the next answer; the last answer stays.
    #[derive(Default)]
    pub(crate) struct Fixed(pub(crate) Mutex<HashMap<String, Vec<Vec<SocketAddr>>>>);

    impl Resolve for Fixed {
        fn lookup<'a>(
            &'a self,
            host: &'a str,
            port: u16,
        ) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send + 'a>> {
            Box::pin(async move {
                if let Ok(ip) = host.parse::<IpAddr>() {
                    return Ok(vec![SocketAddr::new(ip, port)]);
                }
                let mut m = self
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let answers = m
                    .get_mut(host)
                    .ok_or_else(|| io::Error::other("no such host"))?;
                let a = if answers.len() > 1 {
                    answers.remove(0)
                } else {
                    answers[0].clone()
                };
                // The port of the URL, as a real resolver.
                Ok(a.into_iter()
                    .map(|x| SocketAddr::new(x.ip(), port))
                    .collect())
            })
        }
    }

    /// A local server. `answer(path)` gives the status line and the extra header lines. It records each request
    /// head.
    /// The mark in a test body where the server pauses ([`Server`]).
    pub(crate) const SPLIT: &[u8] = b"\0SPLIT\0";

    pub(crate) struct Server {
        pub(crate) addr: SocketAddr,
        heads: Arc<Mutex<Vec<String>>>,
    }

    /// The answer for a path and the request head: status, extra header lines, body.
    pub(crate) type Answer = dyn Fn(&str, &str) -> (u16, String, Vec<u8>) + Send + Sync;

    impl Server {
        async fn start(
            tls: Option<tokio_rustls::TlsAcceptor>,
            answer: impl Fn(&str) -> (u16, String) + Send + Sync + 'static,
        ) -> io::Result<Server> {
            Self::start_full(
                tls,
                Box::new(move |p, _| {
                    let (c, e) = answer(p);
                    (c, e, b"ok".to_vec())
                }),
            )
            .await
        }

        pub(crate) async fn start_full(
            tls: Option<tokio_rustls::TlsAcceptor>,
            answer: Box<Answer>,
        ) -> io::Result<Server> {
            Self::start_on(
                "127.0.0.1:0".parse().map_err(io::Error::other)?,
                tls,
                answer,
            )
            .await
        }

        pub(crate) async fn start_on(
            bind: SocketAddr,
            tls: Option<tokio_rustls::TlsAcceptor>,
            answer: Box<Answer>,
        ) -> io::Result<Server> {
            let l = TcpListener::bind(bind).await?;
            let addr = l.local_addr()?;
            let heads = Arc::new(Mutex::new(Vec::new()));
            let (h, answer) = (heads.clone(), Arc::<Answer>::from(answer));
            tokio::spawn(async move {
                while let Ok((s, _)) = l.accept().await {
                    let (h, answer, tls) = (h.clone(), answer.clone(), tls.clone());
                    tokio::spawn(async move {
                        match tls {
                            Some(t) => {
                                if let Ok(s) = t.accept(s).await {
                                    let _ = serve(s, &h, &*answer).await;
                                }
                            }
                            None => {
                                let _ = serve(s, &h, &*answer).await;
                            }
                        }
                    });
                }
            });
            Ok(Server { addr, heads })
        }

        pub(crate) fn heads(&self) -> Vec<String> {
            self.heads
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    async fn serve<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        mut s: S,
        heads: &Mutex<Vec<String>>,
        answer: &Answer,
    ) -> io::Result<()> {
        let mut buf = Vec::new();
        let mut b = [0u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut b).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&b[..n]);
        }
        // A POST body (REQ-WEB-050) is part of the recorded head.
        let text = String::from_utf8_lossy(&buf).to_ascii_lowercase();
        let len = text
            .split("\r\n")
            .find_map(|l| l.strip_prefix("content-length:"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        let head_len = text.find("\r\n\r\n").map_or(0, |i| i + 4);
        while buf.len() < head_len + len {
            let n = s.read(&mut b).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&b[..n]);
        }
        let head = String::from_utf8_lossy(&buf).into_owned();
        let path = head.split(' ').nth(1).unwrap_or("/").to_owned();
        heads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(head.clone());
        let (code, extra, body) = answer(&path, &head);
        // The test mark SPLIT in a body: the server sends the parts with a pause, so the client gets them as
        // separate frames.
        let mut parts: Vec<&[u8]> = Vec::new();
        let mut rest = body.as_slice();
        while let Some(i) = rest.windows(SPLIT.len()).position(|w| w == SPLIT) {
            parts.push(&rest[..i]);
            rest = &rest[i + SPLIT.len()..];
        }
        parts.push(rest);
        let len: usize = parts.iter().map(|p| p.len()).sum();
        let r = format!(
            "HTTP/1.1 {code} X\r\nContent-Length: {len}\r\nConnection: close\r\n{extra}\r\n"
        );
        s.write_all(r.as_bytes()).await?;
        for (i, p) in parts.iter().enumerate() {
            if i > 0 {
                s.flush().await?;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            s.write_all(p).await?;
        }
        s.shutdown().await
    }

    fn item(url: &str, page: Option<&str>) -> WebItem {
        let mut o: HashMap<String, OwnedVariant> = HashMap::new();
        if let Some(p) = page {
            o.insert(
                "page_url".into(),
                OwnedVariant::try_from(Variant::from(p))
                    .unwrap_or_else(|_| OwnedVariant::from(0u8)),
            );
        }
        let h = HashMap::from([
            ("Cookie".to_owned(), "id=secret-cookie".to_owned()),
            ("Referer".to_owned(), "https://page.test/".to_owned()),
        ]);
        check(url, "file", h, o).unwrap_or_else(|e| panic!("{e:?}"))
    }

    /// A client for tests: `names` resolve to fixed answers (one list for each lookup, the last one repeats), and
    /// `fixed` gives the class of the local test servers.
    pub(crate) fn fetcher(
        roots: RootCertStore,
        names: &[(&str, Vec<Vec<SocketAddr>>)],
        fixed: &[(SocketAddr, Class)],
    ) -> Fetcher {
        let r = Fixed::default();
        {
            let mut m =
                r.0.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (n, a) in names {
                m.insert((*n).to_owned(), a.clone());
            }
        }
        let mut f = Fetcher::with(roots, Arc::new(r)).unwrap_or_else(|e| panic!("{e}"));
        f.fixed = fixed.to_vec();
        f
    }

    async fn go(f: &Fetcher, it: &WebItem) -> Result<(StatusCode, WebUrl), FetchError> {
        let private = f.page_is_private(it.page.as_ref());
        let (r, u, _) = f.get(it, &it.url, None, private).await?;
        Ok((r.status(), u))
    }

    /// When the connect to the first checked address fails, the client tries the next one.
    #[tokio::test]
    async fn next_address_after_a_failed_connect() -> R {
        let v = Server::start(None, |_| (200, String::new())).await?;
        // Nothing listens on 127.0.0.3 at the port of the URL: the connect fails at once.
        let dead = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 3).into(), v.addr.port());
        let names = [("two.test", vec![vec![dead, v.addr]])];
        let classes = [(dead, Class::Public), (v.addr, Class::Public)];
        let f = fetcher(RootCertStore::empty(), &names, &classes);
        let url = format!("http://two.test:{}/v", v.addr.port());
        assert_eq!(go(&f, &item(&url, None)).await?.0, StatusCode::OK);
        // The control: with the dead address only, the request fails.
        let names = [("two.test", vec![vec![dead]])];
        let f = fetcher(RootCertStore::empty(), &names, &classes);
        assert!(matches!(
            go(&f, &item(&url, None)).await,
            Err(FetchError::Io(_))
        ));
        Ok(())
    }

    /// UT-WEB-011: redirects to a loopback, link-local or private address fail, and the target gets no request.
    /// A name that resolves first to the checked address and then to the target: the request goes to the checked
    /// address. A sixth redirect fails, and so does a redirect to another scheme or to a bad port.
    #[tokio::test]
    async fn ut_web_011_redirects_and_addresses() -> R {
        let target = Server::start(None, |_| (200, String::new())).await?;
        let t = target.addr;
        let video = Server::start(None, move |p| match p {
            "/loop" => (302, format!("Location: http://127.0.0.1:{}/\r\n", t.port())),
            "/meta" => (302, "Location: http://169.254.169.254/latest\r\n".into()),
            "/router" => (302, "Location: http://192.168.0.1/\r\n".into()),
            "/ftp" => (302, "Location: ftp://video.test/x\r\n".into()),
            "/bad" => (302, "Location: http://video.test:6000/x\r\n".into()),
            p if p.starts_with("/hop") => {
                let n: u32 = p[4..].parse().unwrap_or(0);
                (302, format!("Location: /hop{}\r\n", n + 1))
            }
            _ => (200, String::new()),
        })
        .await?;
        let v = video.addr;
        // The second answer of rebind.test: a loopback address that the test list does not allow, on the port of
        // the URL.
        let t2 = Server::start_on(
            SocketAddr::new(Ipv4Addr::new(127, 0, 0, 2).into(), v.port()),
            None,
            Box::new(|_, _| (200, String::new(), Vec::new())),
        )
        .await?;
        let names = [
            ("video.test", vec![vec![v]]),
            ("rebind.test", vec![vec![v], vec![t2.addr]]),
        ];
        let f = fetcher(RootCertStore::empty(), &names, &[(v, Class::Public)]);
        let url = |p: &str| format!("http://video.test:{}{p}", v.port());
        for p in ["/loop", "/meta", "/router"] {
            let r = go(&f, &item(&url(p), None)).await;
            assert!(matches!(r, Err(FetchError::Refused(_))), "{p}: {r:?}");
        }
        assert!(matches!(
            go(&f, &item(&url("/ftp"), None)).await,
            Err(FetchError::Refused(_))
        ));
        assert!(matches!(
            go(&f, &item(&url("/bad"), None)).await,
            Err(FetchError::Refused(_))
        ));
        // 5 redirects: /hop0 to /hop5 answers 302 to /hop6 … the sixth redirect fails.
        assert!(matches!(
            go(&f, &item(&url("/hop0"), None)).await,
            Err(FetchError::TooManyRedirects)
        ));
        let five = Server::start(None, |p| match p {
            "/hop5" => (200, String::new()),
            p => (
                302,
                format!(
                    "Location: /hop{}\r\n",
                    p[4..].parse::<u32>().unwrap_or(0) + 1
                ),
            ),
        })
        .await?;
        let f5 = fetcher(RootCertStore::empty(), &[], &[(five.addr, Class::Public)]);
        let r = go(&f5, &item(&format!("http://{}/hop0", five.addr), None)).await?;
        assert_eq!(r.0, StatusCode::OK, "5 redirects are allowed");
        // A direct URL to the loopback.
        let r = go(&f, &item(&format!("http://{t}/"), None)).await;
        assert!(matches!(r, Err(FetchError::Refused(_))), "{r:?}");
        // DNS rebinding: the first answer is checked and used. The next request resolves again, and the second
        // answer is refused.
        let rebind = item(&format!("http://rebind.test:{}/v", v.port()), None);
        assert_eq!(go(&f, &rebind).await?.0, StatusCode::OK);
        let r = go(&f, &rebind).await;
        assert!(matches!(r, Err(FetchError::Refused(_))), "{r:?}");
        assert!(target.heads().is_empty(), "the target got a request");
        assert!(t2.heads().is_empty(), "the rebind target got a request");
        // The control: the target answers when it may be used.
        let ft = fetcher(RootCertStore::empty(), &[], &[(t, Class::Public)]);
        assert_eq!(
            go(&ft, &item(&format!("http://{t}/"), None)).await?.0,
            StatusCode::OK
        );
        assert_eq!(target.heads().len(), 1);
        Ok(())
    }

    /// UT-WEB-020: a private video needs a private page, also after a redirect.
    #[tokio::test]
    async fn ut_web_020_private_needs_private_page() -> R {
        let lan = Server::start(None, |_| (200, String::new())).await?;
        let l = lan.addr;
        let public = Server::start(None, move |_| {
            (302, format!("Location: http://lan.test:{}/v\r\n", l.port()))
        })
        .await?;
        let p = public.addr;
        let names = [
            ("lan.test", vec![vec![l]]),
            ("pub.test", vec![vec![p]]),
            ("page-lan.test", vec![vec![l]]),
            ("page-pub.test", vec![vec![p]]),
        ];
        let f = fetcher(
            RootCertStore::empty(),
            &names,
            &[(l, Class::Private), (p, Class::Public)],
        );
        let lan_url = format!("http://lan.test:{}/v", l.port());
        // The page hosts have the ports of the test servers: the classes are by address and port.
        let page_lan = format!("http://{l}/watch");
        let page_pub = format!("http://{p}/watch");
        // A page name that resolves to a private address does not count.
        let page_name = format!("http://page-lan.test:{}/watch", l.port());
        let r = go(&f, &item(&lan_url, Some(page_lan.as_str()))).await?;
        assert_eq!(
            r.0,
            StatusCode::OK,
            "a page and a video on the home network"
        );
        for page in [
            Some(page_pub.as_str()),
            Some(page_name.as_str()),
            None,
            Some("file:///home/u/a.html"),
        ] {
            let r = go(&f, &item(&lan_url, page)).await;
            assert!(matches!(r, Err(FetchError::Refused(_))), "{page:?}: {r:?}");
        }
        let n = lan.heads().len();
        let r = go(
            &f,
            &item(
                &format!("http://pub.test:{}/v", p.port()),
                Some(page_pub.as_str()),
            ),
        )
        .await;
        assert!(
            matches!(r, Err(FetchError::Refused(_))),
            "a redirect to the home network: {r:?}"
        );
        assert_eq!(
            lan.heads().len(),
            n,
            "the home-network server got a request"
        );
        // A page on the home network: the server that sends the redirect must be on the home network too.
        let mix = Server::start(None, move |path| {
            let to = match path {
                "/home" => format!("http://{l}/v"),
                "/away" => format!("http://{p}/v"),
                _ => return (200, String::new()),
            };
            (302, format!("Location: {to}\r\n"))
        })
        .await?;
        let m = mix.addr;
        let fm = fetcher(
            RootCertStore::empty(),
            &names,
            &[(l, Class::Private), (m, Class::Private), (p, Class::Public)],
        );
        let video = |to: String| item(&to, Some(page_lan.as_str()));
        let r = go(&fm, &video(format!("http://{m}/home"))).await?;
        assert_eq!(r.0, StatusCode::OK, "a redirect in the home network");
        let n = lan.heads().len();
        for to in [
            format!("http://pub.test:{}/v", p.port()),
            // From the home network to the public server, and back.
            format!("http://{m}/away"),
        ] {
            let r = go(&fm, &video(to.clone())).await;
            assert!(matches!(r, Err(FetchError::Refused(_))), "{to}: {r:?}");
        }
        assert_eq!(public.heads().len(), 3, "the control: the public server");
        assert_eq!(
            lan.heads().len(),
            n,
            "a public server led to the home network"
        );
        // A loopback page gives no home-network right.
        let fl = fetcher(
            RootCertStore::empty(),
            &names,
            &[(l, Class::Private), (p, Class::Refused)],
        );
        assert!(!fl.page_is_private(item(&lan_url, Some(page_pub.as_str())).page.as_ref()));
        Ok(())
    }

    /// UT-WEB-030: the headers of the caller go to the origin of the video only, not after a redirect to another
    /// port or host.
    #[tokio::test]
    async fn ut_web_030_headers_only_to_the_origin() -> R {
        let other = Server::start(None, |_| (200, String::new())).await?;
        let o = other.addr;
        let video = Server::start(None, move |p| match p {
            "/away" => (
                302,
                format!("Location: http://video.test:{}/x\r\n", o.port()),
            ),
            "/host" => (302, format!("Location: http://cdn.test:{}/x\r\n", o.port())),
            "/same" => (302, "Location: /v\r\n".into()),
            _ => (200, String::new()),
        })
        .await?;
        let v = video.addr;
        let names = [("video.test", vec![vec![v]]), ("cdn.test", vec![vec![o]])];
        // `other` listens on the same IP as `video`: by port, and by name.
        let f = fetcher(
            RootCertStore::empty(),
            &names,
            &[(v, Class::Public), (o, Class::Public)],
        );
        let url = |p: &str| format!("http://video.test:{}{p}", v.port());
        go(&f, &item(&url("/same"), None)).await?;
        let heads = video.heads();
        assert_eq!(heads.len(), 2);
        for h in &heads {
            assert!(
                h.contains("cookie: id=secret-cookie") && h.contains("referer: https://page.test/"),
                "{h}"
            );
            assert!(h.contains(&format!("host: video.test:{}", v.port())), "{h}");
        }
        go(&f, &item(&url("/away"), None)).await?;
        go(&f, &item(&url("/host"), None)).await?;
        let heads = other.heads();
        assert_eq!(heads.len(), 2);
        for h in &heads {
            assert!(
                !h.contains("secret-cookie") && !h.to_lowercase().contains("referer"),
                "{h}"
            );
        }
        Ok(())
    }

    pub(crate) fn acceptor(name: &str) -> io::Result<tokio_rustls::TlsAcceptor> {
        use tokio_rustls::rustls::ServerConfig;
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/webtls");
        let cert = std::fs::read(dir.join(format!("{name}.der")))?;
        let key = std::fs::read(dir.join(format!("{name}.key.der")))?;
        // ponytail: rustls 0.23.48 deprecates the ring provider (no post-quantum key exchange).
        // The aws-lc-rs provider has it, but it needs cmake and a C toolchain. Before a move, make sure
        // that the Windows cross-build still works.
        #[allow(deprecated)]
        let config = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .and_then(|b| {
                b.with_no_client_auth().with_single_cert(
                    vec![CertificateDer::from(cert)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)),
                )
            })
            .map_err(io::Error::other)?;
        Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
    }

    /// The log reason of each error is fixed text, also when the error holds a text of the
    /// system or of hyper.
    #[tokio::test]
    async fn reason_is_fixed_text() -> R {
        // A real hyper error: the other end of the stream is closed.
        let (a, b) = tokio::io::duplex(64);
        drop(b);
        let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(a)).await?;
        tokio::spawn(conn);
        let req = hyper::Request::new(http_body_util::Empty::<hyper::body::Bytes>::new());
        let e = tx
            .send_request(req)
            .await
            .err()
            .ok_or("the control: no hyper error")?;
        assert_eq!(
            FetchError::Http(e).reason(),
            "the HTTP answer of the web server is not valid"
        );
        let io = FetchError::Io(io::Error::other("secret.example refused"));
        assert_eq!(io.reason(), "the connection to the web server failed");
        for (e, want) in [
            (
                FetchError::Refused("an address that is refused"),
                "an address that is refused",
            ),
            (
                FetchError::TooManyRedirects,
                "the web server sent too many redirects",
            ),
            (
                FetchError::Tls("the certificate is not for this name"),
                "the certificate is not for this name",
            ),
            (FetchError::Timeout, "the web server did not answer in time"),
        ] {
            assert_eq!(e.reason(), want);
        }
        assert_eq!(
            tls_kind(&io::Error::other("secret.example")),
            "the connection failed during the TLS handshake"
        );
        Ok(())
    }

    /// UT-WEB-012: a certificate from the trusted test CA for `web.test` works; a self-signed one and one for
    /// another name fail with a TLS error.
    #[tokio::test]
    async fn ut_web_012_tls_is_checked() -> R {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/webtls");
        let mut roots = RootCertStore::empty();
        roots.add(std::fs::read(dir.join("ca.der"))?.into())?;
        for (cert, ok) in [("good", true), ("self", false), ("wrong", false)] {
            let s = Server::start(Some(acceptor(cert)?), |_| (200, String::new())).await?;
            let f = fetcher(
                roots.clone(),
                &[("web.test", vec![vec![s.addr]])],
                &[(s.addr, Class::Public)],
            );
            let r = go(
                &f,
                &item(&format!("https://web.test:{}/v", s.addr.port()), None),
            )
            .await;
            if ok {
                assert_eq!(r?.0, StatusCode::OK, "{cert}");
            } else {
                let e = r.err().ok_or("no error")?;
                assert!(matches!(e, FetchError::Tls(_)), "{cert}: {e:?}");
                // The text of rustls holds the names; the error and its log text do not.
                let text = format!("{e} {e:?} {}", e.reason());
                assert!(
                    !text.contains("web.test") && !text.contains("other.test"),
                    "{cert}: {text}"
                );
                let want = match cert {
                    "wrong" => "the certificate is not for this name",
                    // webpki: CaUsedAsEndEntity.
                    _ => "the certificate is not valid",
                };
                assert_eq!(e.reason(), want, "{cert}");
            }
        }
        Ok(())
    }

    /// The roots of the test CA.
    pub(crate) fn test_roots() -> io::Result<RootCertStore> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/testdata/webtls");
        let mut roots = RootCertStore::empty();
        roots
            .add(std::fs::read(dir.join("ca.der"))?.into())
            .map_err(io::Error::other)?;
        Ok(roots)
    }

    /// REQ-WEB-012: an https item never makes an http request. A redirect to http is refused before
    /// a request; an http item can go to https.
    #[tokio::test]
    async fn ut_web_012_https_never_goes_to_http() -> R {
        let plain = Server::start(None, |_| (200, String::new())).await?;
        let pp = plain.addr.port();
        let tls = Server::start(Some(acceptor("good")?), move |p| match p {
            "/down" => (302, format!("Location: http://plain.test:{pp}/v\r\n")),
            _ => (200, String::new()),
        })
        .await?;
        let tp = tls.addr.port();
        let plain_up = Server::start(None, move |_| {
            (302, format!("Location: https://web.test:{tp}/v\r\n"))
        })
        .await?;
        let names = [
            ("web.test", vec![vec![tls.addr]]),
            ("plain.test", vec![vec![plain.addr]]),
        ];
        let classes = [
            (tls.addr, Class::Public),
            (plain.addr, Class::Public),
            (plain_up.addr, Class::Public),
        ];
        let f = fetcher(test_roots()?, &names, &classes);
        let r = go(&f, &item(&format!("https://web.test:{tp}/down"), None)).await;
        assert!(matches!(r, Err(FetchError::Refused(_))), "{r:?}");
        assert!(plain.heads().is_empty(), "the http server got a request");
        let (code, at) = go(&f, &item(&format!("http://{}/up", plain_up.addr), None)).await?;
        assert_eq!((code, at.https), (StatusCode::OK, true), "http to https");
        // The control: an http item reaches the same http server.
        let (code, _) = go(&f, &item(&format!("http://plain.test:{pp}/v"), None)).await?;
        assert_eq!(code, StatusCode::OK);
        assert_eq!(plain.heads().len(), 1);
        Ok(())
    }

    /// The system root store loads (REQ-WEB-012: the production roots).
    #[test]
    fn system_roots_load() {
        assert!(Fetcher::new().is_ok());
    }
}
