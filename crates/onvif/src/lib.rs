//! Asynchronous ONVIF device and media operations. Dropping a future cancels it.
//!
//! Credentials are held only in memory. ONVIF requests use a WS-Security
//! UsernameToken digest, or HTTP Digest authentication when the camera asks
//! for it. Use HTTPS when available: neither digest encrypts traffic.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{NaiveDate, TimeDelta, Utc};
use rand::{RngCore, rngs::OsRng};
use reqwest::{Client, header::HeaderValue, redirect::Policy};
use roxmltree::{Document, Node};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::{collections::HashMap, fmt, sync::Mutex, time::Duration};
use url::Url;

const DEVICE: &str = "http://www.onvif.org/ver10/device/wsdl";
const MEDIA: &str = "http://www.onvif.org/ver10/media/wsdl";
const MEDIA2: &str = "http://www.onvif.org/ver20/media/wsdl";
const PTZ: &str = "http://www.onvif.org/ver20/ptz/wsdl";
const SOAP: &str = "http://www.w3.org/2003/05/soap-envelope";
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;

/// A sanitized failure suitable for showing to the user.
#[derive(Debug)]
pub struct Error {
    message: String,
    kind: ErrorKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrorKind {
    /// The camera could not be reached, or stopped answering.
    Network,
    /// The camera rejected the credentials.
    Authentication,
    /// The camera's HTTPS certificate is not trusted.
    Certificate,
    Other,
}

impl Error {
    /// Whether the camera could not be reached or stopped answering, so the
    /// same request may succeed later.
    pub fn is_network(&self) -> bool {
        self.kind == ErrorKind::Network
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

#[derive(Clone, Debug)]
pub struct DeviceInformation {
    pub manufacturer: String,
    pub model: String,
    pub firmware_version: String,
    pub serial_number: String,
}

#[derive(Clone, Debug)]
pub struct Profile {
    pub token: String,
    pub name: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub codec: Option<String>,
    pub audio_codec: Option<String>,
}

/// A connected camera. This type deliberately does not implement Debug.
pub struct Camera {
    pub information: DeviceInformation,
    pub profiles: Vec<Profile>,
    session: Session,
    media_url: Url,
    media_namespace: &'static str,
    ptz_url: Option<Url>,
    ptz_configurations: HashMap<String, String>,
    ptz_options: Mutex<HashMap<String, Option<PtzOptions>>>,
}

/// What every request to one camera shares.
struct Session {
    client: Client,
    device_url: Url,
    username: String,
    password: String,
    /// Added to the local clock for WS-Security timestamps, so a camera whose
    /// clock is off still accepts them.
    clock_offset: TimeDelta,
    /// The camera's HTTP Digest challenge, once it asked for one. Later
    /// requests answer it straight away.
    digest: Mutex<Option<DigestChallenge>>,
}

impl Session {
    async fn open(address: &str, username: &str, password: &str) -> Result<Self, Error> {
        let device_url = device_url(address)?;
        let client = http_client()?;
        // Asking for the time needs no login. A camera that cannot be reached
        // fails here already; one that does not answer usefully gets no offset.
        let clock_offset = match camera_time(&client, &device_url).await {
            Ok(Some(time)) => time - Utc::now(),
            Ok(None) => TimeDelta::zero(),
            Err(error) if matches!(error.kind, ErrorKind::Network | ErrorKind::Certificate) => {
                return Err(error);
            }
            Err(_) => TimeDelta::zero(),
        };
        Ok(Self {
            client,
            device_url,
            username: username.to_owned(),
            password: password.to_owned(),
            clock_offset,
            digest: Mutex::new(None),
        })
    }

    async fn request(
        &self,
        url: &Url,
        namespace: &str,
        operation: &str,
        body: &str,
    ) -> Result<String, Error> {
        // Each use of a nonce needs a higher count, also across concurrent requests.
        let cached = self.digest.lock().unwrap().as_mut().map(|challenge| {
            challenge.count = challenge.count.wrapping_add(1);
            challenge.clone()
        });
        // A cached challenge may have expired: answer the camera's new one
        // once. A fresh challenge that fails means the credentials are wrong.
        let mut renewals = usize::from(cached.is_some());
        let mut challenge = match cached {
            Some(challenge) => challenge,
            None => {
                let mut nonce = [0u8; 20];
                random_bytes(&mut nonce)?;
                let created = created(self.clock_offset);
                let xml = envelope(body, &self.username, &self.password, &nonce, &created);
                match exchange(&self.client, url, namespace, operation, xml, None).await? {
                    Reply::Body(text) => return Ok(text),
                    // A camera that rejects the UsernameToken may still accept
                    // an HTTP Digest login.
                    Reply::Unauthorized(Some(challenge)) => challenge.first_use(),
                    Reply::Unauthorized(None) => return Err(authentication_error()),
                }
            }
        };
        loop {
            let authorization = challenge.authorize(url, &self.username, &self.password)?;
            let xml = unauthenticated_envelope(body);
            match exchange(
                &self.client,
                url,
                namespace,
                operation,
                xml,
                Some(authorization),
            )
            .await?
            {
                Reply::Body(text) => {
                    let mut cached = self.digest.lock().unwrap();
                    match cached.as_mut() {
                        Some(current) if current.nonce == challenge.nonce => {
                            current.count = current.count.max(challenge.count);
                        }
                        _ => *cached = Some(challenge),
                    }
                    return Ok(text);
                }
                Reply::Unauthorized(Some(next)) if renewals > 0 => {
                    renewals -= 1;
                    challenge = next.first_use();
                }
                Reply::Unauthorized(_) => {
                    self.digest.lock().unwrap().take();
                    return Err(authentication_error());
                }
            }
        }
    }
}

/// The WS-Security Created time: the local clock moved to the camera's.
fn created(clock_offset: TimeDelta) -> String {
    Utc::now()
        .checked_add_signed(clock_offset)
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn random_bytes(bytes: &mut [u8]) -> Result<(), Error> {
    OsRng
        .try_fill_bytes(bytes)
        .map_err(|_| error("Could not generate a secure authentication nonce"))
}

/// The parameters of the Digest challenge in a WWW-Authenticate value, which
/// may follow other challenges such as `Basic realm="x", Digest realm=...`.
fn digest_parameters(header: &str) -> Option<&str> {
    // A challenge starts at the beginning or after a comma, outside quotes.
    let mut boundary = true;
    let mut quoted = false;
    let mut escaped = false;
    for (i, c) in header.char_indices() {
        if quoted {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => quoted = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                quoted = true;
                boundary = false;
            }
            ',' => boundary = true,
            c if c.is_whitespace() => {}
            _ => {
                if boundary
                    && let Some((scheme, parameters)) = header[i..].split_once(char::is_whitespace)
                    && scheme.eq_ignore_ascii_case("Digest")
                {
                    return Some(parameters);
                }
                boundary = false;
            }
        }
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DigestAlgorithm {
    Md5,
    Sha256,
}

/// An HTTP Digest challenge (RFC 7616) from a WWW-Authenticate header.
#[derive(Clone, Debug)]
struct DigestChallenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    algorithm: DigestAlgorithm,
    session: bool,
    /// Whether the camera asked for qop=auth; without it, the RFC 2069 form is used.
    qop: bool,
    /// How many requests have answered this nonce, including the current one.
    count: u32,
}

impl DigestChallenge {
    /// Pick the strongest supported challenge among the header values.
    fn select<'a>(headers: impl IntoIterator<Item = &'a HeaderValue>) -> Option<Self> {
        headers
            .into_iter()
            .filter_map(|value| Self::parse(value.to_str().ok()?))
            .max_by_key(|challenge| challenge.algorithm == DigestAlgorithm::Sha256)
    }

    fn parse(header: &str) -> Option<Self> {
        let mut rest = digest_parameters(header)?;
        let mut params = HashMap::new();
        loop {
            rest = rest.trim_start_matches(|c: char| c == ',' || c.is_whitespace());
            let Some((key, after)) = rest.split_once('=') else {
                break;
            };
            let key = key.trim();
            // Another challenge follows in the same header.
            if key.is_empty() || key.contains(char::is_whitespace) {
                break;
            }
            let after = after.trim_start();
            let value = if let Some(quoted) = after.strip_prefix('"') {
                let mut value = String::new();
                let mut chars = quoted.char_indices();
                let mut end = None;
                while let Some((i, c)) = chars.next() {
                    match c {
                        '\\' => value.extend(chars.next().map(|(_, c)| c)),
                        '"' => {
                            end = Some(i + 1);
                            break;
                        }
                        c => value.push(c),
                    }
                }
                rest = &quoted[end?..];
                value
            } else {
                let end = after.find(',').unwrap_or(after.len());
                rest = &after[end..];
                after[..end].trim().to_owned()
            };
            params.insert(key.to_ascii_lowercase(), value);
        }
        let algorithm = params
            .get("algorithm")
            .map_or("MD5".to_owned(), |a| a.to_ascii_uppercase());
        let (algorithm, session) = match algorithm.as_str() {
            "MD5" => (DigestAlgorithm::Md5, false),
            "MD5-SESS" => (DigestAlgorithm::Md5, true),
            "SHA-256" => (DigestAlgorithm::Sha256, false),
            "SHA-256-SESS" => (DigestAlgorithm::Sha256, true),
            _ => return None,
        };
        let qop = match params.get("qop") {
            None => false,
            // Integrity protection (auth-int) is not supported.
            Some(qop) if qop.split(',').any(|q| q.trim() == "auth") => true,
            Some(_) => return None,
        };
        // The -sess hash includes a cnonce, which may only be sent with qop.
        if session && !qop {
            return None;
        }
        Some(Self {
            realm: params.remove("realm")?,
            nonce: params.remove("nonce").filter(|n| !n.is_empty())?,
            opaque: params.remove("opaque"),
            algorithm,
            session,
            qop,
            count: 0,
        })
    }

    fn first_use(mut self) -> Self {
        self.count = 1;
        self
    }

    fn hash(&self, data: &str) -> String {
        let digest: Vec<u8> = match self.algorithm {
            DigestAlgorithm::Md5 => md5::Md5::digest(data.as_bytes()).to_vec(),
            DigestAlgorithm::Sha256 => Sha256::digest(data.as_bytes()).to_vec(),
        };
        digest.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn response(
        &self,
        method: &str,
        uri: &str,
        username: &str,
        password: &str,
        cnonce: &str,
        count: &str,
    ) -> String {
        let mut ha1 = self.hash(&format!("{username}:{}:{password}", self.realm));
        if self.session {
            ha1 = self.hash(&format!("{ha1}:{}:{cnonce}", self.nonce));
        }
        let ha2 = self.hash(&format!("{method}:{uri}"));
        if self.qop {
            self.hash(&format!("{ha1}:{}:{count}:{cnonce}:auth:{ha2}", self.nonce))
        } else {
            self.hash(&format!("{ha1}:{}:{ha2}", self.nonce))
        }
    }

    /// The Authorization header for a POST to `url`, answering this nonce for
    /// the `count`th time.
    fn authorize(&self, url: &Url, username: &str, password: &str) -> Result<HeaderValue, Error> {
        let count = format!("{:08x}", self.count);
        let mut cnonce = [0u8; 16];
        random_bytes(&mut cnonce)?;
        let cnonce: String = cnonce.iter().map(|b| format!("{b:02x}")).collect();
        let uri = &url[url::Position::BeforePath..url::Position::AfterQuery];
        let response = self.response("POST", uri, username, password, &cnonce, &count);
        let algorithm = match (self.algorithm, self.session) {
            (DigestAlgorithm::Md5, false) => "MD5",
            (DigestAlgorithm::Md5, true) => "MD5-sess",
            (DigestAlgorithm::Sha256, false) => "SHA-256",
            (DigestAlgorithm::Sha256, true) => "SHA-256-sess",
        };
        let quote = |value: &str| value.replace('\\', "\\\\").replace('"', "\\\"");
        let mut header = format!(
            r#"Digest username="{}", realm="{}", nonce="{}", uri="{}", algorithm={algorithm}, response="{response}""#,
            quote(username),
            quote(&self.realm),
            quote(&self.nonce),
            quote(uri),
        );
        if self.qop {
            header.push_str(&format!(r#", qop=auth, nc={count}, cnonce="{cnonce}""#));
        }
        if let Some(opaque) = &self.opaque {
            header.push_str(&format!(r#", opaque="{}""#, quote(opaque)));
        }
        HeaderValue::from_bytes(header.as_bytes())
            .map_err(|_| error("The username cannot be sent to the camera"))
    }
}

/// Fetch device information without discovering media services or profiles.
pub async fn device_information(
    address: &str,
    username: &str,
    password: &str,
) -> Result<DeviceInformation, Error> {
    let session = Session::open(address, username, password).await?;
    fetch_device_information(&session).await
}

fn http_client() -> Result<Client, Error> {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .redirect(Policy::none())
        // Cameras are usually on the local network, and their RTSP streams
        // never go through an HTTP proxy either.
        .no_proxy()
        .build()
        .map_err(|_| error("Could not initialize the camera HTTP client"))
}

async fn fetch_device_information(session: &Session) -> Result<DeviceInformation, Error> {
    let xml = session
        .request(
            &session.device_url,
            DEVICE,
            "GetDeviceInformation",
            "<tds:GetDeviceInformation/>",
        )
        .await?;
    parse_information(&xml)
}

/// The camera's UTC clock, if it reports one.
async fn camera_time(
    client: &Client,
    device_url: &Url,
) -> Result<Option<chrono::DateTime<Utc>>, Error> {
    let xml = post(
        client,
        device_url,
        DEVICE,
        "GetSystemDateAndTime",
        unauthenticated_envelope("<tds:GetSystemDateAndTime/>"),
    )
    .await?;
    Ok(parse_camera_time(&xml))
}

/// Connect to an ONVIF device using a host, base URL, or device-service URL.
/// Network requests have bounded connect and overall timeouts.
pub async fn connect(address: &str, username: &str, password: &str) -> Result<Camera, Error> {
    let session = Session::open(address, username, password).await?;
    let information = fetch_device_information(&session).await?;
    let ((media_url, media_namespace), ptz_url) = discover_services(&session).await?;
    let namespace = if media_namespace == MEDIA {
        MEDIA
    } else {
        MEDIA2
    };
    let profiles_xml = session
        .request(
            &media_url,
            namespace,
            "GetProfiles",
            profiles_request(namespace),
        )
        .await?;
    let profiles = parse_profiles(&profiles_xml, namespace)?;
    let ptz_configurations = parse_ptz_configurations(&profiles_xml, namespace)?;

    Ok(Camera {
        information,
        profiles,
        session,
        media_url,
        media_namespace,
        ptz_url,
        ptz_configurations,
        ptz_options: Mutex::new(HashMap::new()),
    })
}

impl Camera {
    /// Discover continuous pan/tilt support for this media profile.
    pub async fn ptz_supported(&self, profile_token: &str) -> Result<bool, Error> {
        Ok(self.ptz_options(profile_token).await?.is_some())
    }

    /// Move continuously at normalized pan and tilt velocities in the range -1 to 1.
    /// The movement expires automatically unless renewed.
    pub async fn ptz_move(&self, profile_token: &str, x: f32, y: f32) -> Result<(), Error> {
        if !x.is_finite()
            || !y.is_finite()
            || !(-1.0..=1.0).contains(&x)
            || !(-1.0..=1.0).contains(&y)
        {
            return Err(error("PTZ velocity must be between -1 and 1"));
        }
        let options = self
            .ptz_options(profile_token)
            .await?
            .ok_or_else(|| error("Continuous pan and tilt are not supported for this profile"))?;
        let url = self
            .ptz_url
            .as_ref()
            .ok_or_else(|| error("Camera has no PTZ service"))?;
        let token = escape(profile_token);
        let space = escape(&options.space);
        let x = options.x.scale(x);
        let y = options.y.scale(y);
        let timeout = options.timeout;
        let body = format!(
            r#"<tptz:ContinuousMove xmlns:tptz="{PTZ}"><tptz:ProfileToken>{token}</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="{x}" y="{y}" space="{space}"/></tptz:Velocity><tptz:Timeout>PT{timeout}S</tptz:Timeout></tptz:ContinuousMove>"#
        );
        let xml = self
            .session
            .request(url, PTZ, "ContinuousMove", &body)
            .await?;
        let doc = parse_document(&xml)?;
        response_node(&doc, PTZ, "ContinuousMoveResponse")?;
        Ok(())
    }

    /// Stop pan and tilt without affecting zoom.
    pub async fn ptz_stop(&self, profile_token: &str) -> Result<(), Error> {
        let url = self
            .ptz_url
            .as_ref()
            .ok_or_else(|| error("Camera has no PTZ service"))?;
        if !self.ptz_configurations.contains_key(profile_token) {
            return Err(error("Profile has no PTZ configuration"));
        }
        let token = escape(profile_token);
        let body = format!(
            r#"<tptz:Stop xmlns:tptz="{PTZ}"><tptz:ProfileToken>{token}</tptz:ProfileToken><tptz:PanTilt>true</tptz:PanTilt><tptz:Zoom>false</tptz:Zoom></tptz:Stop>"#
        );
        let xml = self.session.request(url, PTZ, "Stop", &body).await?;
        let doc = parse_document(&xml)?;
        response_node(&doc, PTZ, "StopResponse")?;
        Ok(())
    }

    async fn ptz_options(&self, profile_token: &str) -> Result<Option<PtzOptions>, Error> {
        let (Some(url), Some(configuration)) =
            (&self.ptz_url, self.ptz_configurations.get(profile_token))
        else {
            return Ok(None);
        };
        if let Some(options) = self.ptz_options.lock().unwrap().get(profile_token).cloned() {
            return Ok(options);
        }
        let configuration = escape(configuration);
        let body = format!(
            r#"<tptz:GetConfigurationOptions xmlns:tptz="{PTZ}"><tptz:ConfigurationToken>{configuration}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"#
        );
        let xml = self
            .session
            .request(url, PTZ, "GetConfigurationOptions", &body)
            .await?;
        let options = parse_ptz_options(&xml)?;
        self.ptz_options
            .lock()
            .unwrap()
            .insert(profile_token.to_owned(), options.clone());
        Ok(options)
    }

    /// Request an RTSP URI for a profile. The returned URI may contain credentials;
    /// callers must not log it or persist it.
    pub async fn stream_uri(&self, profile_token: &str) -> Result<String, Error> {
        let token = escape(profile_token);
        let body = if self.media_namespace == MEDIA {
            format!(
                "<trt:GetStreamUri><trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream><tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup><trt:ProfileToken>{token}</trt:ProfileToken></trt:GetStreamUri>"
            )
        } else {
            format!(
                "<tr2:GetStreamUri><tr2:Protocol>RTSP</tr2:Protocol><tr2:ProfileToken>{token}</tr2:ProfileToken></tr2:GetStreamUri>"
            )
        };
        let xml = self
            .session
            .request(&self.media_url, self.media_namespace, "GetStreamUri", &body)
            .await?;
        let doc = parse_document(&xml)?;
        let response = response_node(&doc, self.media_namespace, "GetStreamUriResponse")?;
        let uri = descendant_text(response, "Uri")
            .ok_or_else(|| error("Camera returned no stream URI"))?;
        stream_url(&uri, &self.session.device_url)
    }
}

/// Find the media and pan/tilt services. Cameras that do not implement
/// GetServices, which older ONVIF versions made optional, are asked for
/// their capabilities instead.
async fn discover_services(session: &Session) -> Result<((Url, &'static str), Option<Url>), Error> {
    let base = &session.device_url;
    let services = session
        .request(
            base,
            DEVICE,
            "GetServices",
            "<tds:GetServices><tds:IncludeCapability>false</tds:IncludeCapability></tds:GetServices>",
        )
        .await
        .and_then(|xml| Ok((parse_services(&xml, base)?, parse_ptz_service(&xml, base)?)));
    match services {
        Err(error) if error.kind == ErrorKind::Other => {
            let xml = session
                .request(
                    base,
                    DEVICE,
                    "GetCapabilities",
                    "<tds:GetCapabilities><tds:Category>All</tds:Category></tds:GetCapabilities>",
                )
                .await
                .map_err(|_| error)?;
            parse_capabilities(&xml, base)
        }
        services => services,
    }
}

/// Media2 returns only profile names and tokens unless configurations are
/// requested by type, so ask for all of them.
fn profiles_request(namespace: &str) -> &'static str {
    if namespace == MEDIA {
        "<trt:GetProfiles/>"
    } else {
        "<tr2:GetProfiles><tr2:Type>All</tr2:Type></tr2:GetProfiles>"
    }
}

fn error(message: &str) -> Error {
    Error {
        message: message.to_owned(),
        kind: ErrorKind::Other,
    }
}

fn network_error(message: &str) -> Error {
    Error {
        message: message.to_owned(),
        kind: ErrorKind::Network,
    }
}

fn device_url(address: &str) -> Result<Url, Error> {
    let address = address.trim();
    if address.is_empty() {
        return Err(error("Enter the camera address"));
    }
    let input = if address.contains("://") {
        address.to_owned()
    } else {
        format!("http://{address}")
    };
    let mut url = Url::parse(&input)
        .map_err(|_| error("Invalid camera address; enter a host or HTTP(S) URL"))?;
    validate_service_url(&url)?;
    if url.path() == "/" {
        url.set_path("/onvif/device_service");
    }
    Ok(url)
}

fn validate_service_url(url: &Url) -> Result<(), Error> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(error("Camera service address must be an HTTP(S) URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(error(
            "Do not include credentials in the camera service address",
        ));
    }
    Ok(())
}

fn same_host(a: &Url, b: &Url) -> bool {
    match (a.host_str(), b.host_str()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// Resolve a service address the camera reported against the device address
/// the user entered. Cameras behind NAT or port forwarding report their own
/// internal address, so a service on another host is reached through the
/// entered scheme, host and port instead. A camera reached over HTTPS is
/// never contacted over plain HTTP.
fn service_url(base: &Url, address: &str) -> Option<Url> {
    let mut url = base.join(address).ok()?;
    validate_service_url(&url).ok()?;
    let downgrade = base.scheme() == "https" && url.scheme() == "http";
    if !same_host(&url, base) || downgrade {
        url.set_scheme(base.scheme()).ok()?;
        url.set_host(base.host_str()).ok()?;
        url.set_port(base.port()).ok()?;
    }
    Some(url)
}

/// Check the stream URI the camera reported, and point it at the host the
/// user entered when the camera reported another, such as its address behind
/// NAT. The RTSP port is kept: it is not the port of the device service.
fn stream_url(uri: &str, base: &Url) -> Result<String, Error> {
    let mut url = Url::parse(uri).map_err(|_| error("Camera returned an invalid stream URI"))?;
    if url.scheme() != "rtsp" && url.scheme() != "rtsps" {
        return Err(error("Camera returned a stream URI that is not RTSP"));
    }
    if same_host(&url, base) {
        return Ok(uri.to_owned());
    }
    url.set_host(base.host_str())
        .map_err(|_| error("Camera returned an invalid stream URI"))?;
    Ok(url.into())
}

fn escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn envelope(body: &str, username: &str, password: &str, nonce: &[u8], created: &str) -> String {
    let mut hash = Sha1::new();
    hash.update(nonce);
    hash.update(created.as_bytes());
    hash.update(password.as_bytes());
    let digest = STANDARD.encode(hash.finalize());
    let nonce = STANDARD.encode(nonce);
    let username = escape(username);
    soap_envelope(
        &format!(
            r#"<s:Header><wsse:Security s:mustUnderstand="1"><wsse:UsernameToken><wsse:Username>{username}</wsse:Username><wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{digest}</wsse:Password><wsse:Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary">{nonce}</wsse:Nonce><wsu:Created>{created}</wsu:Created></wsse:UsernameToken></wsse:Security></s:Header>"#
        ),
        body,
    )
}

fn unauthenticated_envelope(body: &str) -> String {
    soap_envelope("", body)
}

fn soap_envelope(header: &str, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl" xmlns:trt="http://www.onvif.org/ver10/media/wsdl" xmlns:tr2="http://www.onvif.org/ver20/media/wsdl" xmlns:tt="http://www.onvif.org/ver10/schema" xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">{header}<s:Body>{body}</s:Body></s:Envelope>"#
    )
}

enum Reply {
    Body(String),
    /// HTTP 401 or 403, with the strongest supported HTTP Digest challenge.
    Unauthorized(Option<DigestChallenge>),
}

/// Send a request that carries no login, or its own.
async fn post(
    client: &Client,
    url: &Url,
    namespace: &str,
    operation: &str,
    xml: String,
) -> Result<String, Error> {
    match exchange(client, url, namespace, operation, xml, None).await? {
        Reply::Body(text) => Ok(text),
        Reply::Unauthorized(_) => Err(authentication_error()),
    }
}

async fn exchange(
    client: &Client,
    url: &Url,
    namespace: &str,
    operation: &str,
    xml: String,
    authorization: Option<HeaderValue>,
) -> Result<Reply, Error> {
    let content_type =
        format!("application/soap+xml; charset=utf-8; action=\"{namespace}/{operation}\"");
    let mut request = client
        .post(url.clone())
        .header(reqwest::header::CONTENT_TYPE, content_type);
    if let Some(authorization) = authorization {
        request = request.header(reqwest::header::AUTHORIZATION, authorization);
    }
    let mut response = request.body(xml).send().await.map_err(|e| {
        if is_certificate_error(&e) {
            Error {
                message: CERTIFICATE_ERROR.to_owned(),
                kind: ErrorKind::Certificate,
            }
        } else if e.is_timeout() {
            network_error("Camera request timed out; check its address and network connection")
        } else {
            network_error("Could not reach the camera; check its address and network connection")
        }
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Ok(Reply::Unauthorized(DigestChallenge::select(
            response
                .headers()
                .get_all(reqwest::header::WWW_AUTHENTICATE),
        )));
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Ok(Reply::Unauthorized(None));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| network_error("Could not read the camera response"))?
    {
        if chunk.len() as u64 > MAX_RESPONSE - bytes.len() as u64 {
            return Err(error("Camera response is too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| error("Camera returned a response that is not UTF-8 XML"))?;
    if let Ok(doc) = Document::parse(&text)
        && let Some(fault) = doc.descendants().find(|n| n.has_tag_name((SOAP, "Fault")))
    {
        return Err(fault_error(fault));
    }
    if !status.is_success() {
        return Err(Error {
            message: format!(
                "Camera returned HTTP {status} during {operation}; check the service address and camera settings"
            ),
            kind: ErrorKind::Other,
        });
    }
    Ok(Reply::Body(text))
}

const CERTIFICATE_ERROR: &str =
    "Camera HTTPS certificate is not trusted; it may be self-signed or issued for another name";

/// Whether a request failed because the camera's TLS certificate was
/// rejected. The TLS library is not a direct dependency, so its error is
/// recognized by its message anywhere in the chain of causes. Other
/// certificate problems, such as a camera asking for a client certificate,
/// are not about trusting the camera.
fn is_certificate_error(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error
            .to_string()
            .to_ascii_lowercase()
            .contains("invalid peer certificate")
        {
            return true;
        }
        cause = error.source();
    }
    false
}

fn authentication_error() -> Error {
    Error {
        message: "Camera rejected authentication; check the username, password, and camera clock"
            .to_owned(),
        kind: ErrorKind::Authentication,
    }
}

/// Map a SOAP fault to a fixed message by its code and subcodes. The camera's
/// own fault text is never shown, because it may echo request details.
fn fault_error(fault: Node<'_, '_>) -> Error {
    // Subcodes are qualified names such as ter:NotAuthorized; cameras do not
    // agree on the prefixes or even the namespaces, so compare local names.
    let codes: Vec<&str> = fault
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Value")
        .filter_map(|n| n.text())
        .map(|code| code.trim().rsplit(':').next().unwrap_or_default())
        .collect();
    let has = |names: &[&str]| codes.iter().any(|code| names.contains(code));
    if has(&["MessageExpired"]) {
        error("Camera rejected the request time; check the camera clock")
    } else if has(&[
        "NotAuthorized",
        "FailedAuthentication",
        "InvalidSecurity",
        "InvalidSecurityToken",
        "SecurityTokenUnavailable",
        "FailedCheck",
    ]) {
        authentication_error()
    } else if has(&[
        "ActionNotSupported",
        "OptionalActionNotImplemented",
        "NoSuchService",
    ]) {
        error("Camera does not support this ONVIF operation")
    } else if has(&["NoProfile", "NoPTZProfile", "NoConfig", "NoEntity"]) {
        error("Camera no longer has the requested profile or configuration")
    } else {
        error(
            "Camera returned an ONVIF fault; check credentials, camera clock, and service support",
        )
    }
}

fn parse_document(xml: &str) -> Result<Document<'_>, Error> {
    Document::parse(xml).map_err(|_| error("Camera returned malformed XML"))
}

fn response_node<'a, 'input>(
    doc: &'a Document<'input>,
    namespace: &str,
    name: &str,
) -> Result<Node<'a, 'input>, Error> {
    let envelope = doc.root_element();
    if !envelope.has_tag_name((SOAP, "Envelope")) {
        return Err(error("Camera returned an invalid SOAP envelope"));
    }
    let body = envelope
        .children()
        .find(|n| n.has_tag_name((SOAP, "Body")))
        .ok_or_else(|| error("Camera returned an invalid SOAP body"))?;
    body.children()
        .find(|n| n.has_tag_name((namespace, name)))
        .ok_or_else(|| error("Camera returned an unexpected ONVIF response"))
}

fn descendant_text(node: Node<'_, '_>, name: &str) -> Option<String> {
    node.descendants()
        .find(|n| n.is_element() && n.tag_name().name() == name)
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_information(xml: &str) -> Result<DeviceInformation, Error> {
    let doc = parse_document(xml)?;
    let node = response_node(&doc, DEVICE, "GetDeviceInformationResponse")?;
    let field = |name| {
        node.descendants()
            .find(|n| n.is_element() && n.tag_name().name() == name)
            .map(|n| n.text().unwrap_or("").trim().to_owned())
            .ok_or_else(|| error("Camera returned incomplete device information"))
    };
    Ok(DeviceInformation {
        manufacturer: field("Manufacturer")?,
        model: field("Model")?,
        firmware_version: field("FirmwareVersion")?,
        serial_number: field("SerialNumber")?,
    })
}

/// Media and pan/tilt addresses from GetCapabilities, which lists only the
/// original media service.
fn parse_capabilities(xml: &str, base: &Url) -> Result<((Url, &'static str), Option<Url>), Error> {
    let doc = parse_document(xml)?;
    let response = response_node(&doc, DEVICE, "GetCapabilitiesResponse")?;
    let capabilities = response
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Capabilities")
        .ok_or_else(|| error("Camera did not report its capabilities"))?;
    let address = |name: &str| {
        let service = capabilities
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == name)?;
        service_url(base, &descendant_text(service, "XAddr")?)
    };
    let media = address("Media")
        .ok_or_else(|| error("Camera did not advertise a usable ONVIF media service"))?;
    Ok(((media, MEDIA), address("PTZ")))
}

fn parse_camera_time(xml: &str) -> Option<chrono::DateTime<Utc>> {
    let doc = Document::parse(xml).ok()?;
    let response = response_node(&doc, DEVICE, "GetSystemDateAndTimeResponse").ok()?;
    let utc = response
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "UTCDateTime")?;
    fn child<'a, 'input>(parent: Node<'a, 'input>, name: &str) -> Option<Node<'a, 'input>> {
        parent
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == name)
    }
    fn number(parent: Node<'_, '_>, name: &str) -> Option<u32> {
        child(parent, name)?.text()?.trim().parse().ok()
    }
    let date = child(utc, "Date")?;
    let time = child(utc, "Time")?;
    // The answer needs no login, so it may come from anyone on the path.
    // Accept only plausible clocks rather than offsets of millennia.
    let year = i32::try_from(number(date, "Year")?)
        .ok()
        .filter(|year| (2000..=2100).contains(year))?;
    let date = NaiveDate::from_ymd_opt(year, number(date, "Month")?, number(date, "Day")?)?;
    let time = date.and_hms_opt(
        number(time, "Hour")?,
        number(time, "Minute")?,
        number(time, "Second")?,
    )?;
    Some(time.and_utc())
}

fn parse_services(xml: &str, base: &Url) -> Result<(Url, &'static str), Error> {
    let doc = parse_document(xml)?;
    let response = response_node(&doc, DEVICE, "GetServicesResponse")?;
    let mut media2 = None;
    for service in response
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Service")
    {
        let Some(namespace) = descendant_text(service, "Namespace") else {
            continue;
        };
        if namespace != MEDIA && namespace != MEDIA2 {
            continue;
        }
        let Some(address) = descendant_text(service, "XAddr") else {
            continue;
        };
        let Some(url) = service_url(base, &address) else {
            continue;
        };
        if namespace == MEDIA {
            return Ok((url, MEDIA));
        }
        media2 = Some((url, MEDIA2));
    }
    media2.ok_or_else(|| error("Camera did not advertise a usable ONVIF media service"))
}

#[derive(Clone)]
struct PtzOptions {
    space: String,
    x: VelocityRange,
    y: VelocityRange,
    timeout: f64,
}

#[derive(Clone, Copy)]
struct VelocityRange {
    min: f32,
    max: f32,
}

impl VelocityRange {
    fn scale(self, value: f32) -> f32 {
        if value < 0.0 {
            -value * self.min
        } else {
            value * self.max
        }
    }
}

fn parse_ptz_service(xml: &str, base: &Url) -> Result<Option<Url>, Error> {
    let doc = parse_document(xml)?;
    let response = response_node(&doc, DEVICE, "GetServicesResponse")?;
    for service in response
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Service")
    {
        if descendant_text(service, "Namespace").as_deref() != Some(PTZ) {
            continue;
        }
        if let Some(url) =
            descendant_text(service, "XAddr").and_then(|address| service_url(base, &address))
        {
            return Ok(Some(url));
        }
    }
    Ok(None)
}

fn parse_ptz_configurations(xml: &str, namespace: &str) -> Result<HashMap<String, String>, Error> {
    let doc = parse_document(xml)?;
    let response = response_node(&doc, namespace, "GetProfilesResponse")?;
    let mut configurations = HashMap::new();
    for profile in response
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Profiles")
    {
        if let Some((profile_token, configuration_token)) =
            profile.attribute("token").and_then(|token| {
                profile
                    .descendants()
                    .find(|n| {
                        n.is_element() && matches!(n.tag_name().name(), "PTZConfiguration" | "PTZ")
                    })
                    .and_then(|n| n.attribute("token"))
                    .filter(|s| !s.is_empty())
                    .map(|configuration| (token, configuration))
            })
        {
            configurations.insert(profile_token.to_owned(), configuration_token.to_owned());
        }
    }
    Ok(configurations)
}

// XML Schema durations with day/time components, expressed as seconds.
fn duration_seconds(value: &str) -> Option<f64> {
    let value = value.strip_prefix('P')?;
    let mut rest = value;
    let mut total = 0.0;
    let mut found = false;
    if let Some((days, after)) = rest.split_once('D') {
        total += days.parse::<u64>().ok()? as f64 * 86400.0;
        rest = after;
        found = true;
    }
    if !rest.is_empty() {
        rest = rest.strip_prefix('T')?;
        if rest.is_empty() {
            return None;
        }
        for (suffix, multiplier) in [('H', 3600.0), ('M', 60.0), ('S', 1.0)] {
            if let Some((number, after)) = rest.split_once(suffix) {
                let number = number.parse::<f64>().ok()?;
                if !number.is_finite() || number < 0.0 {
                    return None;
                }
                total += number * multiplier;
                rest = after;
                found = true;
            }
        }
    }
    (found && rest.is_empty() && total.is_finite()).then_some(total)
}

fn parse_ptz_options(xml: &str) -> Result<Option<PtzOptions>, Error> {
    let doc = parse_document(xml)?;
    let response = response_node(&doc, PTZ, "GetConfigurationOptionsResponse")?;
    let Some(timeout) = response
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "PTZTimeout")
    else {
        return Ok(None);
    };
    let min = descendant_text(timeout, "Min").and_then(|s| duration_seconds(&s));
    let max = descendant_text(timeout, "Max").and_then(|s| duration_seconds(&s));
    let (Some(min), Some(max)) = (min, max) else {
        return Ok(None);
    };
    // The UI renews at roughly one second. Require a margin and cap how long
    // a lost connection can leave the camera moving.
    if min > max || min > 5.0 || max < 2.0 {
        return Ok(None);
    }
    let timeout = min.max(2.0);
    let range = |node: Node<'_, '_>, name| -> Option<VelocityRange> {
        let node = node
            .children()
            .find(|n| n.is_element() && n.tag_name().name() == name)?;
        let min: f32 = descendant_text(node, "Min")?.parse().ok()?;
        let max: f32 = descendant_text(node, "Max")?.parse().ok()?;
        (min.is_finite() && max.is_finite() && min < 0.0 && max > 0.0)
            .then_some(VelocityRange { min, max })
    };
    for space in response
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "ContinuousPanTiltVelocitySpace")
    {
        if let (Some(uri), Some(x), Some(y)) = (
            descendant_text(space, "URI"),
            range(space, "XRange"),
            range(space, "YRange"),
        ) {
            return Ok(Some(PtzOptions {
                space: uri,
                x,
                y,
                timeout,
            }));
        }
    }
    Ok(None)
}

/// Parse media profiles, skipping any the camera describes invalidly so one
/// bad profile does not hide the others.
fn parse_profiles(xml: &str, namespace: &str) -> Result<Vec<Profile>, Error> {
    let doc = parse_document(xml)?;
    let response = response_node(&doc, namespace, "GetProfilesResponse")?;
    let mut profiles: Vec<Profile> = Vec::new();
    let mut skipped = false;
    for node in response
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "Profiles")
    {
        match parse_profile(node) {
            Some(profile) if !profiles.iter().any(|p| p.token == profile.token) => {
                profiles.push(profile)
            }
            _ => skipped = true,
        }
    }
    if profiles.is_empty() && skipped {
        return Err(error("Camera returned no valid media profiles"));
    }
    Ok(profiles)
}

fn parse_profile(profile: Node<'_, '_>) -> Option<Profile> {
    // Keep the token exactly as sent: the camera expects it back unchanged.
    let token = profile
        .attribute("token")
        .filter(|s| !s.trim().is_empty())?
        .to_owned();
    // The profile's own name is a direct child; configurations have names too.
    let name = profile
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "Name")
        .and_then(|n| n.text())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| token.clone(), str::to_owned);
    let encoder = profile.descendants().find(|n| {
        n.is_element()
            && matches!(
                n.tag_name().name(),
                "VideoEncoderConfiguration" | "VideoEncoder"
            )
    });
    let resolution = encoder.and_then(|n| {
        n.descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "Resolution")
    });
    let width = resolution
        .and_then(|n| descendant_text(n, "Width"))
        .and_then(|s| s.parse().ok());
    let height = resolution
        .and_then(|n| descendant_text(n, "Height"))
        .and_then(|s| s.parse().ok());
    let codec = encoder.and_then(|n| descendant_text(n, "Encoding"));
    let audio_encoder = profile.descendants().find(|n| {
        n.is_element()
            && matches!(
                n.tag_name().name(),
                "AudioEncoderConfiguration" | "AudioEncoder"
            )
    });
    let audio_codec = audio_encoder.and_then(|n| descendant_text(n, "Encoding"));
    Some(Profile {
        token,
        name,
        width,
        height,
        codec,
        audio_codec,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn soap(body: &str) -> String {
        format!(
            "<s:Envelope xmlns:s='{SOAP}' xmlns:d='{DEVICE}' xmlns:m='{MEDIA}' xmlns:p='{PTZ}' xmlns:t='http://www.onvif.org/ver10/schema'><s:Body>{body}</s:Body></s:Envelope>"
        )
    }

    fn options_xml(min: &str, max: &str, space: &str) -> String {
        soap(&format!(
            "<p:GetConfigurationOptionsResponse><p:PTZConfigurationOptions><t:Spaces>{space}</t:Spaces><t:PTZTimeout><t:Min>{min}</t:Min><t:Max>{max}</t:Max></t:PTZTimeout></p:PTZConfigurationOptions></p:GetConfigurationOptionsResponse>"
        ))
    }

    const PAN_TILT_SPACE: &str = "<t:ContinuousPanTiltVelocitySpace><t:URI>urn:space&amp;1</t:URI><t:XRange><t:Min>-0.5</t:Min><t:Max>1</t:Max></t:XRange><t:YRange><t:Min>-1</t:Min><t:Max>0.5</t:Max></t:YRange></t:ContinuousPanTiltVelocitySpace>";

    #[test]
    fn ptz_discovery_is_profile_specific_and_optional() {
        let base = Url::parse("http://camera/onvif/device").unwrap();
        let services = soap(&format!(
            "<d:GetServicesResponse><d:Service><d:Namespace>{PTZ}</d:Namespace><d:XAddr>/ptz</d:XAddr></d:Service></d:GetServicesResponse>"
        ));
        assert_eq!(
            parse_ptz_service(&services, &base)
                .unwrap()
                .unwrap()
                .as_str(),
            "http://camera/ptz"
        );
        let absent = soap("<d:GetServicesResponse/>");
        assert!(parse_ptz_service(&absent, &base).unwrap().is_none());
        let unsafe_url = soap(&format!(
            "<d:GetServicesResponse><d:Service><d:Namespace>{PTZ}</d:Namespace><d:XAddr>http://user:pass@camera/</d:XAddr></d:Service></d:GetServicesResponse>"
        ));
        assert!(parse_ptz_service(&unsafe_url, &base).unwrap().is_none());
        let profiles = soap(
            "<m:GetProfilesResponse><m:Profiles token='a'><t:PTZConfiguration token='config&amp;1'/></m:Profiles><m:Profiles token='b'/></m:GetProfilesResponse>",
        );
        let configs = parse_ptz_configurations(&profiles, MEDIA).unwrap();
        assert_eq!(configs.get("a").map(String::as_str), Some("config&1"));
        assert!(!configs.contains_key("b"));
        let media2 = format!(
            "<s:Envelope xmlns:s='{SOAP}' xmlns:m='{MEDIA2}'><s:Body><m:GetProfilesResponse><m:Profiles token='a'><m:Configurations><m:PTZ token='c'/></m:Configurations></m:Profiles></m:GetProfilesResponse></s:Body></s:Envelope>"
        );
        assert_eq!(
            parse_ptz_configurations(&media2, MEDIA2)
                .unwrap()
                .get("a")
                .map(String::as_str),
            Some("c")
        );
    }

    #[test]
    fn ptz_options_require_safe_timeout_and_bidirectional_space() {
        let options = parse_ptz_options(&options_xml("PT1S", "PT60S", PAN_TILT_SPACE))
            .unwrap()
            .unwrap();
        assert_eq!(options.timeout, 2.0);
        assert_eq!(options.space, "urn:space&1");
        assert_eq!(options.x.scale(-1.0), -0.5);
        assert_eq!(options.y.scale(1.0), 0.5);
        assert_eq!(
            parse_ptz_options(&options_xml("PT3S", "PT1M", PAN_TILT_SPACE))
                .unwrap()
                .unwrap()
                .timeout,
            3.0
        );
        for (min, max, space) in [
            ("PT6S", "PT60S", PAN_TILT_SPACE),
            ("PT0S", "PT1S", PAN_TILT_SPACE),
            ("PT3S", "PT2S", PAN_TILT_SPACE),
            ("invalid", "PT60S", PAN_TILT_SPACE),
            ("PT1S", "PT60S", ""),
        ] {
            assert!(
                parse_ptz_options(&options_xml(min, max, space))
                    .unwrap()
                    .is_none()
            );
        }
        assert_eq!(duration_seconds("P1DT1H2M3.5S"), Some(90123.5));
        assert_eq!(duration_seconds("PTNaNS"), None);
    }

    #[test]
    fn digest_and_escaping_follow_username_token_specification() {
        let xml = envelope(
            "<x/>",
            "a<&\"'",
            "verySecret",
            b"nonce",
            "2020-01-01T00:00:00Z",
        );
        let doc = Document::parse(&xml).unwrap();
        let token = doc
            .descendants()
            .find(|n| n.tag_name().name() == "UsernameToken")
            .unwrap();
        assert_eq!(
            descendant_text(token, "Username").as_deref(),
            Some("a<&\"'")
        );
        let mut hash = Sha1::new();
        hash.update(b"nonce2020-01-01T00:00:00ZverySecret");
        assert_eq!(
            descendant_text(token, "Password").unwrap(),
            STANDARD.encode(hash.finalize())
        );
        assert_eq!(descendant_text(token, "Nonce").as_deref(), Some("bm9uY2U="));
        assert!(!xml.contains("verySecret"));
    }

    #[test]
    fn media2_profiles_request_asks_for_all_configurations() {
        assert_eq!(profiles_request(MEDIA), "<trt:GetProfiles/>");
        let media2 = profiles_request(MEDIA2);
        let xml = envelope(media2, "user", "password", b"nonce", "2020-01-01T00:00:00Z");
        let doc = Document::parse(&xml).unwrap();
        let request = doc
            .descendants()
            .find(|n| n.has_tag_name((MEDIA2, "GetProfiles")))
            .unwrap();
        let types: Vec<_> = request
            .children()
            .filter(|n| n.has_tag_name((MEDIA2, "Type")))
            .map(|n| n.text().unwrap())
            .collect();
        assert_eq!(types, ["All"]);
    }

    fn fault(codes: &str) -> String {
        soap(&format!(
            "<s:Fault xmlns:ter='http://www.onvif.org/ver10/error'><s:Code>{codes}</s:Code><s:Reason><s:Text xml:lang='en'>secret detail</s:Text></s:Reason></s:Fault>"
        ))
    }

    #[test]
    fn faults_map_known_subcodes_to_fixed_messages() {
        let message = |codes: &str| {
            let xml = fault(codes);
            let doc = Document::parse(&xml).unwrap();
            let node = doc
                .descendants()
                .find(|n| n.has_tag_name((SOAP, "Fault")))
                .unwrap();
            let error = fault_error(node);
            assert!(!error.to_string().contains("secret"));
            (error.kind, error.to_string())
        };
        let (kind, _) = message(
            "<s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode>",
        );
        assert_eq!(kind, ErrorKind::Authentication);
        let (kind, text) = message(
            "<s:Value>s:Receiver</s:Value><s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode>",
        );
        assert_eq!(kind, ErrorKind::Other);
        assert_eq!(text, "Camera does not support this ONVIF operation");
        let (_, text) = message(
            "<s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:InvalidArgVal</s:Value><s:Subcode><s:Value>ter:NoProfile</s:Value></s:Subcode></s:Subcode>",
        );
        assert_eq!(
            text,
            "Camera no longer has the requested profile or configuration"
        );
        let (_, text) = message("<s:Value> wsse:MessageExpired </s:Value>");
        assert!(text.contains("clock"));
        let (kind, text) = message("<s:Value>s:Receiver</s:Value>");
        assert_eq!(kind, ErrorKind::Other);
        assert!(text.starts_with("Camera returned an ONVIF fault"));
    }

    #[test]
    fn capabilities_provide_media_and_ptz_addresses() {
        let base = Url::parse("http://camera/onvif/device_service").unwrap();
        let xml = soap(
            "<d:GetCapabilitiesResponse><d:Capabilities><t:Device><t:XAddr>http://camera/onvif/device_service</t:XAddr></t:Device><t:Media><t:XAddr>/onvif/media</t:XAddr></t:Media><t:PTZ><t:XAddr>http://camera/onvif/ptz</t:XAddr></t:PTZ></d:Capabilities></d:GetCapabilitiesResponse>",
        );
        let ((media, namespace), ptz) = parse_capabilities(&xml, &base).unwrap();
        assert_eq!(media.as_str(), "http://camera/onvif/media");
        assert_eq!(namespace, MEDIA);
        assert_eq!(ptz.unwrap().as_str(), "http://camera/onvif/ptz");
        let no_media = soap(
            "<d:GetCapabilitiesResponse><d:Capabilities><t:PTZ><t:XAddr>/ptz</t:XAddr></t:PTZ></d:Capabilities></d:GetCapabilitiesResponse>",
        );
        assert!(parse_capabilities(&no_media, &base).is_err());
    }

    #[test]
    fn reported_addresses_use_the_entered_host_and_keep_https() {
        let resolve = |base: &str, address: &str| {
            service_url(&Url::parse(base).unwrap(), address).map(String::from)
        };
        let nat = "http://public.example:8080/onvif/device_service";
        assert_eq!(
            resolve(nat, "http://192.168.1.10/onvif/media").as_deref(),
            Some("http://public.example:8080/onvif/media")
        );
        assert_eq!(
            resolve(nat, "/onvif/ptz").as_deref(),
            Some("http://public.example:8080/onvif/ptz")
        );
        // Another port on the same host is a separate service, not NAT.
        assert_eq!(
            resolve(nat, "http://PUBLIC.example:8081/media").as_deref(),
            Some("http://public.example:8081/media")
        );
        let secure = "https://camera:8443/onvif/device_service";
        assert_eq!(
            resolve(secure, "http://camera/onvif/media").as_deref(),
            Some("https://camera:8443/onvif/media")
        );
        assert_eq!(
            resolve(secure, "https://camera:9443/onvif/media").as_deref(),
            Some("https://camera:9443/onvif/media")
        );
        assert_eq!(
            resolve(
                "https://[fd00::1]/onvif/device_service",
                "http://10.0.0.2/onvif/media"
            )
            .as_deref(),
            Some("https://[fd00::1]/onvif/media")
        );
        assert_eq!(resolve(secure, "ftp://camera/onvif/media"), None);
        assert_eq!(resolve(secure, "http://user:pw@camera/onvif/media"), None);

        let base = Url::parse(nat).unwrap();
        assert_eq!(
            stream_url("rtsp://user:pw@192.168.1.10:554/live?a=1", &base).unwrap(),
            "rtsp://user:pw@public.example:554/live?a=1"
        );
        assert_eq!(
            stream_url("rtsps://PUBLIC.example/Live%20One", &base).unwrap(),
            "rtsps://PUBLIC.example/Live%20One"
        );
        assert!(stream_url("http://public.example/live", &base).is_err());
        assert!(stream_url("not a uri", &base).is_err());
    }

    #[test]
    fn certificate_errors_are_recognized_in_the_cause_chain() {
        #[derive(Debug)]
        struct Wrapper(std::io::Error);
        impl fmt::Display for Wrapper {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("error sending request")
            }
        }
        impl std::error::Error for Wrapper {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let rejected = Wrapper(std::io::Error::other(
            "invalid peer certificate: UnknownIssuer",
        ));
        assert!(is_certificate_error(&rejected));
        let refused = Wrapper(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(!is_certificate_error(&refused));
        // The camera asking for a client certificate is not about trusting it.
        let client = Wrapper(std::io::Error::other(
            "received fatal alert: CertificateRequired",
        ));
        assert!(!is_certificate_error(&client));
    }

    #[test]
    fn service_selection_prefers_media1_and_resolves_relative_addresses() {
        let xml = soap(&format!(
            "<d:GetServicesResponse><d:Service><d:Namespace>{MEDIA2}</d:Namespace><d:XAddr>/media2</d:XAddr></d:Service><d:Service><d:Namespace>{MEDIA}</d:Namespace><d:XAddr>/media</d:XAddr></d:Service></d:GetServicesResponse>"
        ));
        let (url, namespace) = parse_services(
            &xml,
            &Url::parse("http://camera/onvif/device_service").unwrap(),
        )
        .unwrap();
        assert_eq!(namespace, MEDIA);
        assert_eq!(url.as_str(), "http://camera/media");
    }

    #[test]
    fn parses_profile_and_optional_video_configuration() {
        let xml = soap(
            "<m:GetProfilesResponse><m:Profiles token='one'><t:Name>Main</t:Name><t:VideoEncoderConfiguration><t:Encoding>H264</t:Encoding><t:Resolution><t:Width>1920</t:Width><t:Height>1080</t:Height></t:Resolution></t:VideoEncoderConfiguration><t:AudioEncoderConfiguration><t:Encoding>G711</t:Encoding></t:AudioEncoderConfiguration></m:Profiles><m:Profiles token='two'><t:Name>Audio</t:Name></m:Profiles></m:GetProfilesResponse>",
        );
        let profiles = parse_profiles(&xml, MEDIA).unwrap();
        assert_eq!(profiles.len(), 2);
        assert_eq!(
            (
                profiles[0].width,
                profiles[0].height,
                profiles[0].codec.as_deref()
            ),
            (Some(1920), Some(1080), Some("H264"))
        );
        assert_eq!(profiles[0].audio_codec.as_deref(), Some("G711"));
        assert_eq!(
            (profiles[1].width, profiles[1].codec.as_deref()),
            (None, None)
        );
    }

    #[test]
    fn invalid_profiles_are_skipped_and_empty_names_default_to_the_token() {
        let xml = soap(
            "<m:GetProfilesResponse><m:Profiles token='blank'><t:Name/><t:VideoSourceConfiguration token='v'><t:Name>Source</t:Name></t:VideoSourceConfiguration></m:Profiles><m:Profiles><t:Name>No token</t:Name></m:Profiles><m:Profiles token=''><t:Name>Empty token</t:Name></m:Profiles><m:Profiles token='main'><t:Name>Main</t:Name></m:Profiles><m:Profiles token='main'><t:Name>Duplicate</t:Name></m:Profiles><m:Profiles token='unnamed'/></m:GetProfilesResponse>",
        );
        let profiles = parse_profiles(&xml, MEDIA).unwrap();
        let names: Vec<_> = profiles
            .iter()
            .map(|p| (p.token.as_str(), p.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [("blank", "blank"), ("main", "Main"), ("unnamed", "unnamed")]
        );
        let empty = soap("<m:GetProfilesResponse/>");
        assert!(parse_profiles(&empty, MEDIA).unwrap().is_empty());
    }

    #[test]
    fn profile_tokens_are_kept_as_sent() {
        let xml = soap(
            "<m:GetProfilesResponse><m:Profiles token=' main '><t:Name>Main</t:Name><t:PTZConfiguration token='ptz'/></m:Profiles><m:Profiles token='  '><t:Name>Blank</t:Name></m:Profiles></m:GetProfilesResponse>",
        );
        let profiles = parse_profiles(&xml, MEDIA).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].token, " main ");
        let configurations = parse_ptz_configurations(&xml, MEDIA).unwrap();
        assert_eq!(
            configurations.get(&profiles[0].token).map(String::as_str),
            Some("ptz")
        );
    }

    #[test]
    fn rejects_missing_token_wrong_namespace_and_embedded_credentials() {
        let xml = soap(
            "<m:GetProfilesResponse><m:Profiles><t:Name>Main</t:Name></m:Profiles></m:GetProfilesResponse>",
        );
        assert!(parse_profiles(&xml, MEDIA).is_err());
        assert!(parse_profiles(&xml, MEDIA2).is_err());
        assert!(device_url("http://user:secret@camera/").is_err());
        assert_eq!(
            device_url("camera:8080").unwrap().as_str(),
            "http://camera:8080/onvif/device_service"
        );
    }

    #[test]
    fn parses_media2_encoder_and_empty_device_fields() {
        let xml = format!(
            "<e:Envelope xmlns:e='{SOAP}' xmlns:m='{MEDIA2}' xmlns:t='http://www.onvif.org/ver10/schema'><e:Body><m:GetProfilesResponse><m:Profiles token='p'><t:Name>HD</t:Name><m:Configurations><t:VideoEncoder><t:Encoding>H265</t:Encoding><t:Resolution><t:Width>1280</t:Width><t:Height>720</t:Height></t:Resolution></t:VideoEncoder></m:Configurations></m:Profiles></m:GetProfilesResponse></e:Body></e:Envelope>"
        );
        let profiles = parse_profiles(&xml, MEDIA2).unwrap();
        assert_eq!(
            (
                profiles[0].width,
                profiles[0].height,
                profiles[0].codec.as_deref()
            ),
            (Some(1280), Some(720), Some("H265"))
        );
        let info = soap(
            "<d:GetDeviceInformationResponse><d:Manufacturer>Maker</d:Manufacturer><d:Model>Model</d:Model><d:FirmwareVersion/><d:SerialNumber/></d:GetDeviceInformationResponse>",
        );
        assert_eq!(parse_information(&info).unwrap().serial_number, "");
    }

    /// One request the mock camera expects, and its reply.
    struct Exchange {
        operation: &'static str,
        status: &'static str,
        headers: String,
        body: String,
    }

    fn reply(operation: &'static str, body: String) -> Exchange {
        Exchange {
            operation,
            status: "200 OK",
            headers: String::new(),
            body,
        }
    }

    fn time_reply(time: chrono::DateTime<Utc>) -> Exchange {
        use chrono::{Datelike, Timelike};
        reply(
            "GetSystemDateAndTime",
            soap(&format!(
                "<d:GetSystemDateAndTimeResponse><d:SystemDateAndTime><t:DateTimeType>Manual</t:DateTimeType><t:DaylightSavings>false</t:DaylightSavings><t:UTCDateTime><t:Time><t:Hour>{}</t:Hour><t:Minute>{}</t:Minute><t:Second>{}</t:Second></t:Time><t:Date><t:Year>{}</t:Year><t:Month>{}</t:Month><t:Day>{}</t:Day></t:Date></t:UTCDateTime></d:SystemDateAndTime></d:GetSystemDateAndTimeResponse>",
                time.hour(),
                time.minute(),
                time.second(),
                time.year(),
                time.month(),
                time.day()
            )),
        )
    }

    const INFORMATION: &str = "<d:GetDeviceInformationResponse><d:Manufacturer>Maker</d:Manufacturer><d:Model>Model</d:Model><d:FirmwareVersion/><d:SerialNumber>123</d:SerialNumber></d:GetDeviceInformationResponse>";

    /// A request the mock camera received.
    struct Received {
        headers: String,
        body: String,
    }

    impl Received {
        fn created(&self) -> chrono::DateTime<Utc> {
            let doc = Document::parse(&self.body).unwrap();
            let created = descendant_text(doc.root_element(), "Created").unwrap();
            chrono::DateTime::parse_from_rfc3339(&created)
                .unwrap()
                .with_timezone(&Utc)
        }
    }

    /// Serves the exchanges in order, one connection each, and returns the
    /// camera address and, once joined, what it received.
    fn serve(exchanges: Vec<Exchange>) -> (String, std::thread::JoinHandle<Vec<Received>>) {
        use std::io::{Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let server = std::thread::spawn(move || {
            exchanges
                .into_iter()
                .map(|exchange| {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    let body_start = loop {
                        let n = stream.read(&mut buffer).unwrap();
                        assert_ne!(n, 0);
                        request.extend_from_slice(&buffer[..n]);
                        if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                    };
                    let headers = std::str::from_utf8(&request[..body_start])
                        .unwrap()
                        .to_owned();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (key, value) = line.split_once(':')?;
                            key.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    while request.len() < body_start + length {
                        let n = stream.read(&mut buffer).unwrap();
                        assert_ne!(n, 0);
                        request.extend_from_slice(&buffer[..n]);
                    }
                    let body = std::str::from_utf8(&request[body_start..body_start + length])
                        .unwrap()
                        .to_owned();
                    let action = format!("/{}\"", exchange.operation);
                    assert!(
                        headers.contains(&action),
                        "expected {} in {headers}",
                        exchange.operation
                    );
                    // A client that rejects the reply part-way closes the
                    // connection, so writing the rest may fail.
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {}\r\nContent-Type: application/soap+xml\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        exchange.status,
                        exchange.headers,
                        exchange.body.len(),
                        exchange.body
                    );
                    Received { headers, body }
                })
                .collect()
        });
        (address, server)
    }

    #[test]
    fn parses_the_camera_utc_clock() {
        let time = chrono::DateTime::parse_from_rfc3339("2024-02-29T23:59:58Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(parse_camera_time(&time_reply(time).body), Some(time));
        let local_only = soap(
            "<d:GetSystemDateAndTimeResponse><d:SystemDateAndTime><t:LocalDateTime><t:Time><t:Hour>1</t:Hour><t:Minute>2</t:Minute><t:Second>3</t:Second></t:Time><t:Date><t:Year>2024</t:Year><t:Month>1</t:Month><t:Day>1</t:Day></t:Date></t:LocalDateTime></d:SystemDateAndTime></d:GetSystemDateAndTimeResponse>",
        );
        assert_eq!(parse_camera_time(&local_only), None);
        let invalid = time_reply(time).body.replace(">29<", ">30<");
        assert_eq!(parse_camera_time(&invalid), None);
        // An unauthenticated answer must not move the clock by millennia.
        for year in ["262142", "1999", "2101", "-5"] {
            let hostile = time_reply(time)
                .body
                .replace(">2024<", &format!(">{year}<"));
            assert_eq!(parse_camera_time(&hostile), None, "{year}");
        }
        let edge = time_reply(time)
            .body
            .replace(">2024<", ">2100<")
            // 2100 is not a leap year.
            .replace(">29<", ">28<");
        assert!(parse_camera_time(&edge).is_some());
    }

    #[test]
    fn timestamps_survive_any_clock_offset() {
        let now = Utc::now();
        for offset in [TimeDelta::MAX, TimeDelta::MIN] {
            let created = chrono::DateTime::parse_from_rfc3339(&created(offset)).unwrap();
            assert!((created.with_timezone(&Utc) - now).abs() < TimeDelta::seconds(5));
        }
        let ahead = chrono::DateTime::parse_from_rfc3339(&created(TimeDelta::hours(1))).unwrap();
        assert!(
            (ahead.with_timezone(&Utc) - now - TimeDelta::hours(1)).abs() < TimeDelta::seconds(5)
        );
    }

    #[tokio::test]
    async fn timestamps_follow_the_camera_clock() {
        let camera_time = Utc::now() - TimeDelta::minutes(10);
        let (address, server) = serve(vec![
            time_reply(camera_time),
            reply("GetDeviceInformation", soap(INFORMATION)),
        ]);
        device_information(&address, "user", "password")
            .await
            .unwrap();
        let received = server.join().unwrap();
        assert!(!received[0].body.contains("Security"));
        let skew = received[1].created() - camera_time;
        assert!(skew.abs() < TimeDelta::seconds(5), "{skew}");
    }

    #[tokio::test]
    async fn a_camera_without_a_clock_answer_gets_no_offset() {
        let fault = soap(
            "<s:Fault><s:Code><s:Value>s:Sender</s:Value></s:Code><s:Reason><s:Text xml:lang='en'>no</s:Text></s:Reason></s:Fault>",
        );
        let (address, server) = serve(vec![
            Exchange {
                status: "400 Bad Request",
                ..reply("GetSystemDateAndTime", fault)
            },
            reply("GetDeviceInformation", soap(INFORMATION)),
        ]);
        device_information(&address, "user", "password")
            .await
            .unwrap();
        let received = server.join().unwrap();
        let skew = received[1].created() - Utc::now();
        assert!(skew.abs() < TimeDelta::seconds(5), "{skew}");
    }

    #[tokio::test]
    async fn an_unreachable_camera_fails_with_a_network_error() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = closed.local_addr().unwrap().to_string();
        drop(closed);
        let error = device_information(&address, "user", "password")
            .await
            .unwrap_err();
        assert!(error.is_network());
    }

    #[tokio::test]
    async fn falls_back_to_capabilities_when_services_are_not_supported() {
        let unsupported = fault(
            "<s:Value>s:Receiver</s:Value><s:Subcode><s:Value>ter:ActionNotSupported</s:Value></s:Subcode>",
        );
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
            Exchange {
                status: "500 Internal Server Error",
                ..reply("GetServices", unsupported)
            },
            reply(
                "GetCapabilities",
                soap(
                    "<d:GetCapabilitiesResponse><d:Capabilities><t:Media><t:XAddr>/media</t:XAddr></t:Media></d:Capabilities></d:GetCapabilitiesResponse>",
                ),
            ),
            reply(
                "GetProfiles",
                soap(
                    "<m:GetProfilesResponse><m:Profiles token='main'><t:Name>Main</t:Name></m:Profiles></m:GetProfilesResponse>",
                ),
            ),
        ]);
        let camera = connect(&address, "user", "password").await.unwrap();
        assert_eq!(camera.profiles[0].token, "main");
        assert!(camera.ptz_url.is_none());
        let received = server.join().unwrap();
        assert!(received[4].headers.starts_with("POST /media "));
    }

    #[tokio::test]
    async fn authentication_faults_do_not_fall_back() {
        let denied = fault(
            "<s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode>",
        );
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
            Exchange {
                status: "400 Bad Request",
                ..reply("GetServices", denied)
            },
        ]);
        let Err(error) = connect(&address, "user", "password").await else {
            panic!("connected despite an authentication fault");
        };
        assert_eq!(error.kind, ErrorKind::Authentication);
        server.join().unwrap();
    }

    #[test]
    fn digest_responses_match_the_rfc_examples() {
        // RFC 2617, section 3.5.
        let challenge = DigestChallenge::parse(
            r#"Digest realm="testrealm@host.com", qop="auth,auth-int", nonce="dcd98b7102dd2f0e8b11d0f600bfb0c093", opaque="5ccc069c403ebaf9f0171e9517f40e41""#,
        )
        .unwrap();
        assert_eq!(challenge.algorithm, DigestAlgorithm::Md5);
        assert_eq!(
            challenge.opaque.as_deref(),
            Some("5ccc069c403ebaf9f0171e9517f40e41")
        );
        assert_eq!(
            challenge.response(
                "GET",
                "/dir/index.html",
                "Mufasa",
                "Circle Of Life",
                "0a4f113b",
                "00000001"
            ),
            "6629fae49393a05397450978507c4ef1"
        );
        // RFC 7616, section 3.9.1.
        let header = |algorithm| {
            format!(
                r#"Digest realm="http-auth@example.org", qop="auth, auth-int", algorithm={algorithm}, nonce="7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v", opaque="FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS""#
            )
        };
        let response = |algorithm| {
            DigestChallenge::parse(&header(algorithm))
                .unwrap()
                .response(
                    "GET",
                    "/dir/index.html",
                    "Mufasa",
                    "Circle of Life",
                    "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
                    "00000001",
                )
        };
        assert_eq!(response("MD5"), "8ca523f5e9506fed4657c9700eebdbec");
        assert_eq!(
            response("SHA-256"),
            "753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1"
        );
        let values = [
            HeaderValue::from_str(&header("MD5")).unwrap(),
            HeaderValue::from_str(&header("SHA-256")).unwrap(),
            HeaderValue::from_static("Basic realm=\"camera\""),
        ];
        assert_eq!(
            DigestChallenge::select(&values).unwrap().algorithm,
            DigestAlgorithm::Sha256
        );
        assert!(DigestChallenge::parse("Basic realm=\"camera\"").is_none());
        assert!(
            DigestChallenge::parse("Digest realm=\"a\", nonce=\"b\", qop=\"auth-int\"").is_none()
        );
        assert!(
            DigestChallenge::parse("Digest realm=\"a\", nonce=\"b\", algorithm=SHA-512-256")
                .is_none()
        );
        assert!(DigestChallenge::parse("Digest realm=\"a\"").is_none());
        // The -sess hash needs a cnonce, which is only sent with qop.
        assert!(
            DigestChallenge::parse("Digest realm=\"a\", nonce=\"b\", algorithm=MD5-sess").is_none()
        );
        assert!(
            DigestChallenge::parse(
                "Digest realm=\"a\", nonce=\"b\", algorithm=SHA-256-sess, qop=\"auth\""
            )
            .is_some()
        );
    }

    #[test]
    fn digest_challenges_are_found_after_other_schemes() {
        let challenge = DigestChallenge::parse(
            r#"Basic realm="x, Digest realm=fake", charset="UTF-8", Digest realm="camera", nonce="n", qop=auth"#,
        )
        .unwrap();
        assert_eq!(
            (challenge.realm.as_str(), challenge.nonce.as_str()),
            ("camera", "n")
        );
        let lower = DigestChallenge::parse(r#"  digest realm="r", nonce="m""#).unwrap();
        assert_eq!(lower.nonce, "m");
        // A quoted "Digest" is part of another challenge's value.
        assert!(DigestChallenge::parse(r#"Basic realm="a, Digest realm=b, nonce=c""#).is_none());
        assert!(DigestChallenge::parse(r#"Bearer realm="a", Basic realm="b""#).is_none());
    }

    #[test]
    fn digest_authorization_quotes_values_and_counts_uses() {
        let challenge = DigestChallenge::parse(
            r#"Digest realm="cam \"1\"", nonce="abc", qop=auth, algorithm=MD5-sess"#,
        )
        .unwrap()
        .first_use();
        assert_eq!(challenge.realm, "cam \"1\"");
        let url = Url::parse("http://camera/onvif/device_service?x=1").unwrap();
        let header = challenge.authorize(&url, "a\"b", "pw").unwrap();
        let header = header.to_str().unwrap();
        assert!(header.starts_with(r#"Digest username="a\"b", realm="cam \"1\"", nonce="abc", uri="/onvif/device_service?x=1", algorithm=MD5-sess, response=""#));
        assert!(header.contains(", qop=auth, nc=00000001, cnonce=\""));
        assert!(!header.contains("pw"));
    }

    fn authorization(received: &Received) -> Option<&str> {
        received.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("authorization")
                .then_some(value.trim())
        })
    }

    #[tokio::test]
    async fn falls_back_to_http_digest_and_renews_expired_nonces() {
        let challenge = |nonce: &str| Exchange {
            status: "401 Unauthorized",
            headers: format!(
                "WWW-Authenticate: Basic realm=\"camera\"\r\nWWW-Authenticate: Digest realm=\"camera\", nonce=\"{nonce}\", qop=\"auth\"\r\n"
            ),
            ..reply("GetDeviceInformation", String::new())
        };
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            challenge("first"),
            reply("GetDeviceInformation", soap(INFORMATION)),
            reply(
                "GetServices",
                soap(&format!(
                    "<d:GetServicesResponse><d:Service><d:Namespace>{MEDIA}</d:Namespace><d:XAddr>/media</d:XAddr></d:Service></d:GetServicesResponse>"
                )),
            ),
            Exchange {
                operation: "GetProfiles",
                ..challenge("second")
            },
            reply(
                "GetProfiles",
                soap(
                    "<m:GetProfilesResponse><m:Profiles token='main'><t:Name>Main</t:Name></m:Profiles></m:GetProfilesResponse>",
                ),
            ),
        ]);
        let camera = connect(&address, "user", "super-secret").await.unwrap();
        assert_eq!(camera.profiles[0].token, "main");
        let received = server.join().unwrap();
        assert!(received.iter().all(|r| !r.body.contains("super-secret")));
        // The first attempt uses a UsernameToken, the retry HTTP Digest only.
        assert!(received[1].body.contains("UsernameToken"));
        assert!(authorization(&received[1]).is_none());
        let digest: Vec<_> = received[2..]
            .iter()
            .map(|r| {
                assert!(!r.body.contains("UsernameToken"));
                authorization(r).unwrap()
            })
            .collect();
        assert!(digest[0].contains(r#"nonce="first""#) && digest[0].contains("nc=00000001"));
        // Later requests answer the cached challenge without a new round trip.
        assert!(digest[1].contains(r#"nonce="first""#) && digest[1].contains("nc=00000002"));
        assert!(digest[2].contains(r#"nonce="first""#) && digest[2].contains("nc=00000003"));
        // An expired nonce is renewed once.
        assert!(digest[3].contains(r#"nonce="second""#) && digest[3].contains("nc=00000001"));
        assert!(digest[0].contains(r#"uri="/onvif/device_service""#));
        assert!(digest[2].contains(r#"uri="/media""#));
    }

    #[tokio::test]
    async fn rejected_digest_credentials_fail_without_looping() {
        let challenge = Exchange {
            status: "401 Unauthorized",
            headers: "WWW-Authenticate: Digest realm=\"camera\", nonce=\"n\"\r\n".to_owned(),
            ..reply("GetDeviceInformation", String::new())
        };
        let again = Exchange {
            headers: challenge.headers.clone(),
            ..reply("GetDeviceInformation", String::new())
        };
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            challenge,
            Exchange {
                status: "401 Unauthorized",
                ..again
            },
        ]);
        let error = device_information(&address, "user", "wrong")
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Authentication);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn fetches_device_information_without_media_discovery() {
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
        ]);
        let info = device_information(&address, "user", "password")
            .await
            .unwrap();
        assert_eq!(info.manufacturer, "Maker");
        assert_eq!(info.model, "Model");
        assert_eq!(info.firmware_version, "");
        assert_eq!(info.serial_number, "123");
        let received = server.join().unwrap();
        assert!(
            received
                .iter()
                .all(|r| r.headers.starts_with("POST /onvif/device_service "))
        );
    }

    #[tokio::test]
    async fn exchanges_device_services_profiles_and_stream_uri() {
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
            reply(
                "GetServices",
                soap(&format!(
                    "<d:GetServicesResponse><d:Service><d:Namespace>{MEDIA}</d:Namespace><d:XAddr>/media</d:XAddr></d:Service><d:Service><d:Namespace>{PTZ}</d:Namespace><d:XAddr>/ptz</d:XAddr></d:Service></d:GetServicesResponse>"
                )),
            ),
            reply(
                "GetProfiles",
                soap(
                    "<m:GetProfilesResponse><m:Profiles token='one&amp;two'><t:Name>Main</t:Name><t:PTZConfiguration token='config&amp;1'/></m:Profiles><m:Profiles token='fixed'><t:Name>Fixed</t:Name></m:Profiles></m:GetProfilesResponse>",
                ),
            ),
            reply(
                "GetStreamUri",
                soap(
                    "<m:GetStreamUriResponse><m:MediaUri><t:Uri>rtsp://camera/live</t:Uri></m:MediaUri></m:GetStreamUriResponse>",
                ),
            ),
            reply(
                "GetConfigurationOptions",
                options_xml("PT1S", "PT60S", PAN_TILT_SPACE),
            ),
            reply("ContinuousMove", soap("<p:ContinuousMoveResponse/>")),
            reply("Stop", soap("<p:StopResponse/>")),
        ]);
        let camera = connect(&address, "user", "super-secret").await.unwrap();
        assert_eq!(camera.information.model, "Model");
        assert_eq!(camera.profiles[0].token, "one&two");
        assert_eq!(
            camera.stream_uri(&camera.profiles[0].token).await.unwrap(),
            format!("rtsp://{}/live", address.split(':').next().unwrap())
        );
        assert!(!camera.ptz_supported("fixed").await.unwrap());
        assert!(camera.ptz_supported("one&two").await.unwrap());
        assert!(camera.ptz_move("one&two", f32::NAN, 0.0).await.is_err());
        camera.ptz_move("one&two", -1.0, 1.0).await.unwrap();
        camera.ptz_stop("one&two").await.unwrap();

        let received = server.join().unwrap();
        let body = |operation: &str| {
            &received
                .iter()
                .find(|r| r.headers.contains(&format!("/{operation}\"")))
                .unwrap()
                .body
        };
        assert!(received.iter().all(|r| !r.body.contains("super-secret")));
        assert!(body("GetStreamUri").contains("one&amp;two"));
        assert!(body("GetConfigurationOptions").contains("config&amp;1"));
        let movement = body("ContinuousMove");
        assert!(movement.contains("one&amp;two"));
        assert!(movement.contains("urn:space&amp;1"));
        assert!(movement.contains("x=\"-0.5\""));
        assert!(movement.contains("y=\"0.5\""));
        assert!(movement.contains("PT2S"));
        assert!(body("Stop").contains("<tptz:PanTilt>true</tptz:PanTilt>"));
        assert!(body("Stop").contains("<tptz:Zoom>false</tptz:Zoom>"));
        let mut nonces: Vec<_> = received
            .iter()
            .skip(1)
            .map(|r| {
                let doc = Document::parse(&r.body).unwrap();
                descendant_text(doc.root_element(), "Nonce").unwrap()
            })
            .collect();
        let count = nonces.len();
        nonces.sort();
        nonces.dedup();
        assert_eq!(nonces.len(), count);
    }

    #[tokio::test]
    async fn faults_sent_with_http_200_are_errors() {
        // Some cameras send faults with a success status.
        let denied = fault(
            "<s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:NotAuthorized</s:Value></s:Subcode>",
        );
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", denied),
        ]);
        let error = device_information(&address, "user", "password")
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Authentication);
        assert!(!error.to_string().contains("secret"));
        server.join().unwrap();

        let missing = fault(
            "<s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:InvalidArgVal</s:Value><s:Subcode><s:Value>ter:NoProfile</s:Value></s:Subcode></s:Subcode>",
        );
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
            reply(
                "GetServices",
                soap(&format!(
                    "<d:GetServicesResponse><d:Service><d:Namespace>{MEDIA}</d:Namespace><d:XAddr>/media</d:XAddr></d:Service></d:GetServicesResponse>"
                )),
            ),
            reply(
                "GetProfiles",
                soap(
                    "<m:GetProfilesResponse><m:Profiles token='main'><t:Name>Main</t:Name></m:Profiles></m:GetProfilesResponse>",
                ),
            ),
            reply("GetStreamUri", missing),
        ]);
        let camera = connect(&address, "user", "password").await.unwrap();
        let error = camera.stream_uri("main").await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Other);
        assert_eq!(
            error.to_string(),
            "Camera no longer has the requested profile or configuration"
        );
        server.join().unwrap();
    }

    #[tokio::test]
    async fn responses_are_limited_in_size() {
        // Trailing whitespace keeps the reply valid XML at any size.
        let padded = |size: usize| {
            let mut body = soap(INFORMATION);
            body.push_str(&" ".repeat(size - body.len()));
            body
        };
        let limit = MAX_RESPONSE as usize;
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", padded(limit)),
        ]);
        let info = device_information(&address, "user", "password")
            .await
            .unwrap();
        assert_eq!(info.model, "Model");
        server.join().unwrap();

        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", padded(limit + 1)),
        ]);
        let error = device_information(&address, "user", "password")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Camera response is too large");
        assert!(!error.is_network());
        server.join().unwrap();
    }

    #[tokio::test]
    async fn media2_cameras_are_asked_for_a_media2_stream_uri() {
        let media2 = |body: &str| {
            format!(
                "<s:Envelope xmlns:s='{SOAP}' xmlns:m2='{MEDIA2}' xmlns:t='http://www.onvif.org/ver10/schema'><s:Body>{body}</s:Body></s:Envelope>"
            )
        };
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
            reply(
                "GetServices",
                soap(&format!(
                    "<d:GetServicesResponse><d:Service><d:Namespace>{MEDIA2}</d:Namespace><d:XAddr>/media2</d:XAddr></d:Service></d:GetServicesResponse>"
                )),
            ),
            reply(
                "GetProfiles",
                media2(
                    "<m2:GetProfilesResponse><m2:Profiles token='main&amp;1'><m2:Name>Main</m2:Name></m2:Profiles></m2:GetProfilesResponse>",
                ),
            ),
            reply(
                "GetStreamUri",
                media2(
                    "<m2:GetStreamUriResponse><m2:Uri>rtsp://camera:8554/live</m2:Uri></m2:GetStreamUriResponse>",
                ),
            ),
        ]);
        let camera = connect(&address, "user", "password").await.unwrap();
        assert_eq!(camera.profiles[0].token, "main&1");
        assert_eq!(
            camera.stream_uri("main&1").await.unwrap(),
            format!("rtsp://{}:8554/live", address.split(':').next().unwrap())
        );
        let received = server.join().unwrap();
        let request = received.last().unwrap();
        assert!(request.headers.starts_with("POST /media2 "));
        assert!(
            request
                .headers
                .contains(&format!("action=\"{MEDIA2}/GetStreamUri\""))
        );
        let doc = Document::parse(&request.body).unwrap();
        let call = doc
            .descendants()
            .find(|n| n.has_tag_name((MEDIA2, "GetStreamUri")))
            .unwrap();
        let child = |name| {
            call.children()
                .find(|n| n.has_tag_name((MEDIA2, name)))
                .and_then(|n| n.text())
        };
        assert_eq!(child("Protocol"), Some("RTSP"));
        assert_eq!(child("ProfileToken"), Some("main&1"));
        // Media2 has no Media1 stream setup.
        assert!(!request.body.contains("StreamSetup"));
    }

    #[tokio::test]
    async fn pan_tilt_without_a_movement_timeout_is_unsupported() {
        let no_timeout = soap(&format!(
            "<p:GetConfigurationOptionsResponse><p:PTZConfigurationOptions><t:Spaces>{PAN_TILT_SPACE}</t:Spaces></p:PTZConfigurationOptions></p:GetConfigurationOptionsResponse>"
        ));
        // A camera that cannot bound a movement might never stop.
        assert!(parse_ptz_options(&no_timeout).unwrap().is_none());
        let (address, server) = serve(vec![
            time_reply(Utc::now()),
            reply("GetDeviceInformation", soap(INFORMATION)),
            reply(
                "GetServices",
                soap(&format!(
                    "<d:GetServicesResponse><d:Service><d:Namespace>{MEDIA}</d:Namespace><d:XAddr>/media</d:XAddr></d:Service><d:Service><d:Namespace>{PTZ}</d:Namespace><d:XAddr>/ptz</d:XAddr></d:Service></d:GetServicesResponse>"
                )),
            ),
            reply(
                "GetProfiles",
                soap(
                    "<m:GetProfilesResponse><m:Profiles token='main'><t:Name>Main</t:Name><t:PTZConfiguration token='ptz'/></m:Profiles></m:GetProfilesResponse>",
                ),
            ),
            reply("GetConfigurationOptions", no_timeout),
        ]);
        let camera = connect(&address, "user", "password").await.unwrap();
        assert!(!camera.ptz_supported("main").await.unwrap());
        // Movement is refused without asking the camera again.
        let error = camera.ptz_move("main", 0.5, 0.0).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Continuous pan and tilt are not supported for this profile"
        );
        assert_eq!(server.join().unwrap().len(), 5);
    }
}
