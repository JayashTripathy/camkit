//! The SOAP side of the ONVIF face: recognise an operation, scan out the few fields we need, and
//! build the reply from a template. We only ever parse requests and we fully control responses, so
//! no general XML library is needed: an operation is known by its element's local name (whatever
//! namespace prefix a client uses), and a handful of leaf elements are read by name.

use super::sha1::sha1;
use super::{now_utc, uuid, Config, Device};
use crate::auth::{base64, from_base64, Login};
use std::net::IpAddr;

/// Namespaces declared once on every response envelope, so templates can use the prefixes.
const NS: &str = "xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
     xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\" \
     xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\" \
     xmlns:tt=\"http://www.onvif.org/ver10/schema\"";

const PROFILE_TOKEN: &str = "Profile_1";
const SOURCE_TOKEN: &str = "VideoSource_1";
const VSC_TOKEN: &str = "VideoSourceConfig_1";
const VEC_TOKEN: &str = "VideoEncoderConfig_1";

/// Answers one request. `path` is the HTTP path, which tells the device and media services apart
/// for the few operations both define. Returns an HTTP status and the SOAP envelope to send back.
pub fn dispatch(path: &str, request: &str, config: &Config, advertised: IpAddr) -> (u16, String) {
    let operation = operation(request).unwrap_or_default();
    let device = &config.device;
    // GetSystemDateAndTime must stay open: a client calls it first to set the clock it needs to
    // compute the login digest.
    if let Some(login) = &config.login {
        if operation != "GetSystemDateAndTime" && !authorized(request, login) {
            return not_authorized();
        }
    }
    let is_media = path.contains("media");
    let body = match operation.as_str() {
        "GetSystemDateAndTime" => system_date_and_time(),
        "GetDeviceInformation" => device_information(device),
        "GetCapabilities" => capabilities(config, advertised),
        "GetServices" => services(config, advertised),
        "GetScopes" => get_scopes(device),
        "GetHostname" => hostname(),
        "GetNetworkInterfaces" => network_interfaces(device, advertised),
        // Both the device and media services define GetServiceCapabilities; the path says which.
        "GetServiceCapabilities" if is_media => media_capabilities(),
        "GetServiceCapabilities" => device_capabilities(),
        "GetVideoSources" => video_sources(device),
        "GetVideoSourceConfigurations" => source_configurations(device),
        "GetVideoSourceConfiguration" => source_configuration(device),
        "GetVideoSourceConfigurationOptions" => source_options(device),
        "GetVideoEncoderConfigurations" => encoder_configurations(device),
        "GetVideoEncoderConfiguration" => encoder_configuration(device),
        "GetVideoEncoderConfigurationOptions" => encoder_options(device),
        "GetProfiles" => profiles(device, false),
        "GetProfile" => profiles(device, true),
        "GetStreamUri" => stream_uri(config, advertised),
        // Deliberately unimplemented, e.g. GetSnapshotUri: this camera has no still image.
        _ => {
            let text = format!("The action {operation} is not supported");
            return (400, fault("s:Receiver", "ter:ActionNotSupported", &text));
        }
    };
    (200, envelope(&body))
}

/// The answer to a wrong login, or none.
pub fn not_authorized() -> (u16, String) {
    (400, fault("s:Sender", "ter:NotAuthorized", "The action is not authorized"))
}

fn envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope {NS}><s:Body>{body}</s:Body></s:Envelope>"
    )
}

fn fault(code: &str, subcode: &str, reason: &str) -> String {
    envelope(&format!(
        "<s:Fault xmlns:ter=\"http://www.onvif.org/ver10/error\">\
         <s:Code><s:Value>{code}</s:Value>\
         <s:Subcode><s:Value>{subcode}</s:Value></s:Subcode></s:Code>\
         <s:Reason><s:Text xml:lang=\"en\">{}</s:Text></s:Reason></s:Fault>",
        esc(reason)
    ))
}

fn system_date_and_time() -> String {
    let (year, month, day, hour, minute, second) = now_utc();
    format!(
        "<tds:GetSystemDateAndTimeResponse><tds:SystemDateAndTime>\
         <tt:DateTimeType>Manual</tt:DateTimeType>\
         <tt:DaylightSavings>false</tt:DaylightSavings>\
         <tt:TimeZone><tt:TZ>UTC0</tt:TZ></tt:TimeZone>\
         <tt:UTCDateTime>\
         <tt:Time><tt:Hour>{hour}</tt:Hour><tt:Minute>{minute}</tt:Minute><tt:Second>{second}</tt:Second></tt:Time>\
         <tt:Date><tt:Year>{year}</tt:Year><tt:Month>{month}</tt:Month><tt:Day>{day}</tt:Day></tt:Date>\
         </tt:UTCDateTime>\
         </tds:SystemDateAndTime></tds:GetSystemDateAndTimeResponse>"
    )
}

fn device_information(device: &Device) -> String {
    format!(
        "<tds:GetDeviceInformationResponse>\
         <tds:Manufacturer>camkit</tds:Manufacturer>\
         <tds:Model>Fake Camera</tds:Model>\
         <tds:FirmwareVersion>{}</tds:FirmwareVersion>\
         <tds:SerialNumber>{}</tds:SerialNumber>\
         <tds:HardwareId>FakeCamera</tds:HardwareId>\
         </tds:GetDeviceInformationResponse>",
        env!("CARGO_PKG_VERSION"),
        esc(&device.serial),
    )
}

fn capabilities(config: &Config, advertised: IpAddr) -> String {
    format!(
        "<tds:GetCapabilitiesResponse><tds:Capabilities>\
         <tt:Device><tt:XAddr>{}</tt:XAddr></tt:Device>\
         <tt:Media><tt:XAddr>{}</tt:XAddr>\
         <tt:StreamingCapabilities>\
         <tt:RTPMulticast>false</tt:RTPMulticast>\
         <tt:RTP_TCP>true</tt:RTP_TCP>\
         <tt:RTP_RTSP_TCP>true</tt:RTP_RTSP_TCP>\
         </tt:StreamingCapabilities></tt:Media>\
         </tds:Capabilities></tds:GetCapabilitiesResponse>",
        esc(&config.device_xaddr(advertised)),
        esc(&config.media_xaddr(advertised)),
    )
}

fn services(config: &Config, advertised: IpAddr) -> String {
    let service = |namespace: &str, xaddr: String, minor: u32| {
        format!(
            "<tds:Service>\
             <tds:Namespace>{namespace}</tds:Namespace>\
             <tds:XAddr>{}</tds:XAddr>\
             <tds:Version><tt:Major>2</tt:Major><tt:Minor>{minor}</tt:Minor></tds:Version>\
             </tds:Service>",
            esc(&xaddr)
        )
    };
    format!(
        "<tds:GetServicesResponse>{}{}</tds:GetServicesResponse>",
        service("http://www.onvif.org/ver10/device/wsdl", config.device_xaddr(advertised), 60,),
        service("http://www.onvif.org/ver10/media/wsdl", config.media_xaddr(advertised), 60,),
    )
}

fn get_scopes(device: &Device) -> String {
    scopes(device)
        .split(' ')
        .map(|item| {
            format!("<tds:Scopes><tt:ScopeDef>Fixed</tt:ScopeDef><tt:ScopeItem>{item}</tt:ScopeItem></tds:Scopes>")
        })
        .collect::<String>()
        .pipe(|items| format!("<tds:GetScopesResponse>{items}</tds:GetScopesResponse>"))
}

fn video_sources(device: &Device) -> String {
    format!(
        "<trt:GetVideoSourcesResponse>\
         <trt:VideoSources token=\"VideoSource_1\">\
         <tt:Framerate>{}</tt:Framerate>\
         <tt:Resolution><tt:Width>{}</tt:Width><tt:Height>{}</tt:Height></tt:Resolution>\
         </trt:VideoSources></trt:GetVideoSourcesResponse>",
        device.fps, device.width, device.height,
    )
}

/// The children of a VideoSourceConfiguration, shared by the profile and the config getters.
fn source_config_body(device: &Device) -> String {
    format!(
        "<tt:Name>VideoSourceConfig</tt:Name><tt:UseCount>1</tt:UseCount>\
         <tt:SourceToken>{SOURCE_TOKEN}</tt:SourceToken>\
         <tt:Bounds x=\"0\" y=\"0\" width=\"{}\" height=\"{}\"/>",
        device.width, device.height,
    )
}

/// The children of a VideoEncoderConfiguration.
fn encoder_config_body(device: &Device) -> String {
    let codec_block = if device.codec == "H264" {
        "<tt:H264><tt:GovLength>25</tt:GovLength><tt:H264Profile>Main</tt:H264Profile></tt:H264>"
    } else {
        ""
    };
    format!(
        "<tt:Name>VideoEncoderConfig</tt:Name><tt:UseCount>1</tt:UseCount>\
         <tt:Encoding>{codec}</tt:Encoding>\
         <tt:Resolution><tt:Width>{w}</tt:Width><tt:Height>{h}</tt:Height></tt:Resolution>\
         <tt:Quality>5</tt:Quality>\
         <tt:RateControl><tt:FrameRateLimit>{fps}</tt:FrameRateLimit>\
         <tt:EncodingInterval>1</tt:EncodingInterval><tt:BitrateLimit>4096</tt:BitrateLimit></tt:RateControl>\
         {codec_block}\
         <tt:Multicast><tt:Address><tt:Type>IPv4</tt:Type><tt:IPv4Address>0.0.0.0</tt:IPv4Address></tt:Address>\
         <tt:Port>0</tt:Port><tt:TTL>1</tt:TTL><tt:AutoStart>false</tt:AutoStart></tt:Multicast>\
         <tt:SessionTimeout>PT60S</tt:SessionTimeout>",
        codec = device.codec,
        w = device.width,
        h = device.height,
        fps = device.fps,
    )
}

fn profiles(device: &Device, single: bool) -> String {
    let (element, response) = if single {
        ("trt:Profile", "trt:GetProfileResponse")
    } else {
        ("trt:Profiles", "trt:GetProfilesResponse")
    };
    let profile = format!(
        "<{element} token=\"{PROFILE_TOKEN}\" fixed=\"true\">\
         <tt:Name>mainstream</tt:Name>\
         <tt:VideoSourceConfiguration token=\"{VSC_TOKEN}\">{}</tt:VideoSourceConfiguration>\
         <tt:VideoEncoderConfiguration token=\"{VEC_TOKEN}\">{}</tt:VideoEncoderConfiguration>\
         </{element}>",
        source_config_body(device),
        encoder_config_body(device),
    );
    format!("<{response}>{profile}</{response}>")
}

fn source_configurations(device: &Device) -> String {
    format!(
        "<trt:GetVideoSourceConfigurationsResponse>\
         <trt:Configurations token=\"{VSC_TOKEN}\">{}</trt:Configurations>\
         </trt:GetVideoSourceConfigurationsResponse>",
        source_config_body(device),
    )
}

fn source_configuration(device: &Device) -> String {
    format!(
        "<trt:GetVideoSourceConfigurationResponse>\
         <trt:Configuration token=\"{VSC_TOKEN}\">{}</trt:Configuration>\
         </trt:GetVideoSourceConfigurationResponse>",
        source_config_body(device),
    )
}

fn encoder_configurations(device: &Device) -> String {
    format!(
        "<trt:GetVideoEncoderConfigurationsResponse>\
         <trt:Configurations token=\"{VEC_TOKEN}\">{}</trt:Configurations>\
         </trt:GetVideoEncoderConfigurationsResponse>",
        encoder_config_body(device),
    )
}

fn encoder_configuration(device: &Device) -> String {
    format!(
        "<trt:GetVideoEncoderConfigurationResponse>\
         <trt:Configuration token=\"{VEC_TOKEN}\">{}</trt:Configuration>\
         </trt:GetVideoEncoderConfigurationResponse>",
        encoder_config_body(device),
    )
}

fn encoder_options(device: &Device) -> String {
    format!(
        "<trt:GetVideoEncoderConfigurationOptionsResponse><trt:Options>\
         <tt:QualityRange><tt:Min>1</tt:Min><tt:Max>10</tt:Max></tt:QualityRange>\
         <tt:H264>\
         <tt:ResolutionsAvailable><tt:Width>{w}</tt:Width><tt:Height>{h}</tt:Height></tt:ResolutionsAvailable>\
         <tt:GovLengthRange><tt:Min>1</tt:Min><tt:Max>120</tt:Max></tt:GovLengthRange>\
         <tt:FrameRateRange><tt:Min>1</tt:Min><tt:Max>{fps}</tt:Max></tt:FrameRateRange>\
         <tt:EncodingIntervalRange><tt:Min>1</tt:Min><tt:Max>1</tt:Max></tt:EncodingIntervalRange>\
         <tt:H264ProfilesSupported>Main</tt:H264ProfilesSupported>\
         </tt:H264></trt:Options></trt:GetVideoEncoderConfigurationOptionsResponse>",
        w = device.width,
        h = device.height,
        fps = device.fps,
    )
}

fn source_options(device: &Device) -> String {
    format!(
        "<trt:GetVideoSourceConfigurationOptionsResponse><trt:Options>\
         <tt:BoundsRange>\
         <tt:XRange><tt:Min>0</tt:Min><tt:Max>0</tt:Max></tt:XRange>\
         <tt:YRange><tt:Min>0</tt:Min><tt:Max>0</tt:Max></tt:YRange>\
         <tt:WidthRange><tt:Min>{w}</tt:Min><tt:Max>{w}</tt:Max></tt:WidthRange>\
         <tt:HeightRange><tt:Min>{h}</tt:Min><tt:Max>{h}</tt:Max></tt:HeightRange>\
         </tt:BoundsRange>\
         <tt:VideoSourceTokensAvailable>{SOURCE_TOKEN}</tt:VideoSourceTokensAvailable>\
         </trt:Options></trt:GetVideoSourceConfigurationOptionsResponse>",
        w = device.width,
        h = device.height,
    )
}

fn device_capabilities() -> String {
    "<tds:GetServiceCapabilitiesResponse><tds:Capabilities>\
     <tds:Network IPFilter=\"false\" ZeroConfiguration=\"false\" IPVersion6=\"false\" DynDNS=\"false\"/>\
     <tds:System DiscoveryResolve=\"false\" DiscoveryBye=\"true\" RemoteDiscovery=\"false\" \
     SystemBackup=\"false\" SystemLogging=\"false\" FirmwareUpgrade=\"false\"/>\
     </tds:Capabilities></tds:GetServiceCapabilitiesResponse>"
        .to_string()
}

fn media_capabilities() -> String {
    "<trt:GetServiceCapabilitiesResponse>\
     <trt:Capabilities SnapshotUri=\"false\" Rotation=\"false\" VideoSourceMode=\"false\" OSD=\"false\">\
     <trt:ProfileCapabilities MaximumNumberOfProfiles=\"1\"/>\
     <trt:StreamingCapabilities RTPMulticast=\"false\" RTP_TCP=\"true\" RTP_RTSP_TCP=\"true\"/>\
     </trt:Capabilities></trt:GetServiceCapabilitiesResponse>"
        .to_string()
}

fn network_interfaces(device: &Device, advertised: IpAddr) -> String {
    format!(
        "<tds:GetNetworkInterfacesResponse><tds:NetworkInterfaces token=\"eth0\">\
         <tt:Enabled>true</tt:Enabled>\
         <tt:Info><tt:Name>eth0</tt:Name><tt:HwAddress>{mac}</tt:HwAddress><tt:MTU>1500</tt:MTU></tt:Info>\
         <tt:IPv4><tt:Enabled>true</tt:Enabled><tt:Config>\
         <tt:Manual><tt:Address>{ip}</tt:Address><tt:PrefixLength>24</tt:PrefixLength></tt:Manual>\
         <tt:DHCP>false</tt:DHCP></tt:Config></tt:IPv4>\
         </tds:NetworkInterfaces></tds:GetNetworkInterfacesResponse>",
        mac = esc(&device.mac),
        ip = advertised,
    )
}

fn hostname() -> String {
    "<tds:GetHostnameResponse><tds:HostnameInformation>\
     <tt:FromDHCP>false</tt:FromDHCP><tt:Name>camkit</tt:Name>\
     </tds:HostnameInformation></tds:GetHostnameResponse>"
        .to_string()
}

fn stream_uri(config: &Config, advertised: IpAddr) -> String {
    format!(
        "<trt:GetStreamUriResponse><trt:MediaUri>\
         <tt:Uri>{}</tt:Uri>\
         <tt:InvalidAfterConnect>false</tt:InvalidAfterConnect>\
         <tt:InvalidAfterReboot>false</tt:InvalidAfterReboot>\
         <tt:Timeout>PT0S</tt:Timeout>\
         </trt:MediaUri></trt:GetStreamUriResponse>",
        esc(&config.stream_uri(advertised)),
    )
}

/// Space-separated ONVIF scopes, also used in discovery. Each item must be one token.
pub fn scopes(device: &Device) -> String {
    let safe: String = device
        .name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' })
        .collect();
    format!(
        "onvif://www.onvif.org/type/video_encoder \
         onvif://www.onvif.org/Profile/Streaming \
         onvif://www.onvif.org/hardware/FakeCamera \
         onvif://www.onvif.org/name/{safe}"
    )
}

// ---- WS-Discovery envelopes -------------------------------------------------------------------

const DISCOVERY_NS: &str = "xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" \
     xmlns:a=\"http://schemas.xmlsoap.org/ws/2004/08/addressing\" \
     xmlns:d=\"http://schemas.xmlsoap.org/ws/2005/04/discovery\" \
     xmlns:dn=\"http://www.onvif.org/ver10/network/wsdl\"";

/// A reply to a Probe, carrying this camera and the address of its device service.
pub fn probe_match(config: &Config, advertised: IpAddr, probe_id: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope {DISCOVERY_NS}><s:Header>\
         <a:MessageID>urn:uuid:{}</a:MessageID>\
         <a:RelatesTo>{}</a:RelatesTo>\
         <a:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</a:To>\
         <a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</a:Action>\
         <d:AppSequence InstanceId=\"1\" MessageNumber=\"1\"/>\
         </s:Header><s:Body><d:ProbeMatches>{}</d:ProbeMatches></s:Body></s:Envelope>",
        uuid(),
        esc(probe_id),
        probe_match_entry(config, advertised),
    )
}

/// A Probe to broadcast when scanning: asks every NetworkVideoTransmitter on the network to answer
/// with its address. The counterpart to the ProbeMatch our own discovery responder sends.
pub fn probe() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope {DISCOVERY_NS}><s:Header>\
         <a:MessageID>urn:uuid:{}</a:MessageID>\
         <a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>\
         <a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</a:Action>\
         </s:Header><s:Body>\
         <d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe>\
         </s:Body></s:Envelope>",
        uuid(),
    )
}

/// A one-off announcement, sent to the group when the camera comes up.
pub fn hello(config: &Config, advertised: IpAddr) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
         <s:Envelope {DISCOVERY_NS}><s:Header>\
         <a:MessageID>urn:uuid:{}</a:MessageID>\
         <a:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</a:To>\
         <a:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Hello</a:Action>\
         <d:AppSequence InstanceId=\"1\" MessageNumber=\"1\"/>\
         </s:Header><s:Body><d:Hello>{}</d:Hello></s:Body></s:Envelope>",
        uuid(),
        probe_match_entry(config, advertised),
    )
}

/// The device description shared by ProbeMatch and Hello.
fn probe_match_entry(config: &Config, advertised: IpAddr) -> String {
    format!(
        "<a:EndpointReference><a:Address>urn:uuid:{}</a:Address></a:EndpointReference>\
         <d:Types>dn:NetworkVideoTransmitter tds:Device</d:Types>\
         <d:Scopes>{}</d:Scopes>\
         <d:XAddrs>{}</d:XAddrs>\
         <d:MetadataVersion>1</d:MetadataVersion>",
        esc(&config.device.uuid),
        scopes(&config.device),
        esc(&config.device_xaddr(advertised)),
    )
}

// ---- request scanning -------------------------------------------------------------------------

/// Whether a login in the request's WS-UsernameToken is right. Freshness of the created time is
/// not checked: a fake camera needs no replay protection.
fn authorized(request: &str, login: &Login) -> bool {
    if element_text(request, "Username") != Some(login.user.as_str()) {
        return false;
    }
    let Some(password) = element_text(request, "Password") else {
        return false;
    };
    // A client may send the password as plain text instead of a digest.
    if request.contains("#PasswordText") {
        return password == login.password;
    }
    let mut hashed = from_base64(element_text(request, "Nonce").unwrap_or_default());
    hashed.extend_from_slice(element_text(request, "Created").unwrap_or_default().as_bytes());
    hashed.extend_from_slice(login.password.as_bytes());
    base64(&sha1(&hashed)) == password
}

/// The local name of the first element inside the SOAP Body: the operation being called. For a
/// WS-Discovery message this is Probe, Hello or Bye.
pub fn operation(xml: &str) -> Option<String> {
    let after_body = after_open_tag(xml, "Body")?;
    local_name_at(&xml[after_body..]).map(str::to_string)
}

/// The text of the first leaf element with this local name, or None. Returns "" for an empty one.
pub fn element_text<'a>(xml: &'a str, local: &str) -> Option<&'a str> {
    let mut from = 0;
    while let Some(relative) = xml[from..].find('<') {
        let tag = from + relative + 1;
        let rest = &xml[tag..];
        if rest.starts_with('/') || rest.starts_with('?') || rest.starts_with('!') {
            from = tag;
            continue;
        }
        let name = local_name_at(rest)?;
        let close = rest.find('>')?;
        if name == local {
            if rest[..close].ends_with('/') {
                return Some("");
            }
            let content = tag + close + 1;
            let end = xml[content..].find('<')?;
            return Some(xml[content..content + end].trim());
        }
        from = tag + close + 1;
    }
    None
}

/// The byte just after the first opening tag with this local name.
fn after_open_tag(xml: &str, local: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(relative) = xml[from..].find('<') {
        let tag = from + relative + 1;
        let rest = &xml[tag..];
        let close = rest.find('>')?;
        let is_element = !rest.starts_with('/') && !rest.starts_with('?') && !rest.starts_with('!');
        if is_element && local_name_at(rest) == Some(local) && !rest[..close].ends_with('/') {
            return Some(tag + close + 1);
        }
        from = tag + close + 1;
    }
    None
}

/// The element name at the start of `rest` (just past a `<`), without its namespace prefix.
fn local_name_at(rest: &str) -> Option<&str> {
    let end = rest.find(|c: char| c == '>' || c == '/' || c.is_whitespace())?;
    let name = &rest[..end];
    Some(name.rsplit(':').next().unwrap_or(name))
}

// ---- reading a discovery reply (the client side) ----------------------------------------------

/// Everything useful in a ProbeMatch reply: one entry per camera. A reply normally wraps each
/// camera in a `ProbeMatch` element, but some devices (our own `serve` among them) put the fields
/// straight inside `ProbeMatches`, so that form is read too.
pub fn parse_matches(xml: &str) -> Vec<super::Found> {
    let mut entries = elements(xml, "ProbeMatch");
    if entries.is_empty() {
        entries = elements(xml, "ProbeMatches");
    }
    entries.into_iter().map(parse_entry).collect()
}

fn parse_entry(entry: &str) -> super::Found {
    let scopes = element_text(entry, "Scopes").unwrap_or_default();
    super::Found {
        endpoint: element_text(entry, "Address").unwrap_or_default().to_string(),
        xaddrs: element_text(entry, "XAddrs")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_string)
            .collect(),
        name: scope_value(scopes, "name"),
        hardware: scope_value(scopes, "hardware"),
        location: scope_value(scopes, "location"),
        types: element_text(entry, "Types").filter(|types| !types.is_empty()).map(str::to_string),
    }
}

/// The value of one ONVIF scope, e.g. `name` from `onvif://www.onvif.org/name/Front%20Door`.
/// Scope values are percent-encoded, so they are decoded back to plain text.
fn scope_value(scopes: &str, category: &str) -> Option<String> {
    let prefix = format!("onvif://www.onvif.org/{category}/");
    scopes
        .split_whitespace()
        .find_map(|item| item.strip_prefix(prefix.as_str()))
        .map(percent_decode)
        .filter(|value| !value.is_empty())
}

/// The inner XML of every element with this local name. Same-name elements never nest in the
/// replies we read, so the first closing tag with the name ends each one.
fn elements<'a>(xml: &'a str, local: &str) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut base = 0;
    while base <= xml.len() {
        let Some(after) = after_open_tag(&xml[base..], local) else {
            break;
        };
        let content = base + after;
        let Some(close) = close_tag(&xml[content..], local) else {
            break;
        };
        out.push(&xml[content..content + close]);
        base = content + close + 2;
    }
    out
}

/// The offset of the next `</…local>` closing tag.
fn close_tag(xml: &str, local: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(relative) = xml[from..].find("</") {
        let start = from + relative;
        if local_name_at(&xml[start + 2..]) == Some(local) {
            return Some(start);
        }
        from = start + 2;
    }
    None
}

/// Decodes `%XX` escapes in a scope value. Anything that is not a valid escape is left as is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(high << 4 | low);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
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

/// A tiny helper so one expression can flow into a format, kept local to this module.
trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl Pipe for String {}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> Config {
        Config {
            bind_host: [0, 0, 0, 0].into(),
            onvif_port: 8000,
            rtsp_port: 8554,
            path: "/live".into(),
            advertise: Some([10, 0, 0, 5].into()),
            host_concrete: None,
            login: None,
            device: Device {
                uuid: "11111111-2222-3333-4444-555555555555".into(),
                serial: "ABC123".into(),
                mac: "02:11:22:33:44:55".into(),
                name: "camkit".into(),
                codec: "H264",
                width: 1280,
                height: 720,
                fps: 25,
            },
        }
    }

    #[test]
    fn finds_the_operation_whatever_the_prefix() {
        let body = "<s:Envelope><s:Body><trt:GetStreamUri xmlns:trt=\"x\"/></s:Body></s:Envelope>";
        assert_eq!(operation(body).as_deref(), Some("GetStreamUri"));
        let other = "<SOAP-ENV:Envelope><SOAP-ENV:Body><tds:GetProfiles/></SOAP-ENV:Body></SOAP-ENV:Envelope>";
        assert_eq!(operation(other).as_deref(), Some("GetProfiles"));
    }

    #[test]
    fn reads_leaf_elements() {
        let xml = "<a:MessageID>urn:uuid:abc</a:MessageID><Types>  dn:NVT </Types>";
        assert_eq!(element_text(xml, "MessageID"), Some("urn:uuid:abc"));
        assert_eq!(element_text(xml, "Types"), Some("dn:NVT"));
        assert_eq!(element_text(xml, "Missing"), None);
    }

    #[test]
    fn reads_a_probe_match_with_scopes() {
        let reply = "<s:Envelope><s:Body><d:ProbeMatches><d:ProbeMatch>\
            <a:EndpointReference><a:Address>urn:uuid:abc</a:Address></a:EndpointReference>\
            <d:Types>dn:NetworkVideoTransmitter tds:Device</d:Types>\
            <d:Scopes>onvif://www.onvif.org/name/Front%20Door \
            onvif://www.onvif.org/hardware/Q6075</d:Scopes>\
            <d:XAddrs>http://192.168.1.64/onvif/device_service</d:XAddrs>\
            </d:ProbeMatch></d:ProbeMatches></s:Body></s:Envelope>";
        let found = parse_matches(reply);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].endpoint, "urn:uuid:abc");
        assert_eq!(found[0].name.as_deref(), Some("Front Door"));
        assert_eq!(found[0].hardware.as_deref(), Some("Q6075"));
        assert_eq!(found[0].xaddrs, ["http://192.168.1.64/onvif/device_service"]);
    }

    #[test]
    fn reads_the_bare_probe_matches_form() {
        // Our own serve, and some devices, put the fields straight inside ProbeMatches.
        let reply = "<s:Body><d:ProbeMatches>\
            <a:EndpointReference><a:Address>urn:uuid:xyz</a:Address></a:EndpointReference>\
            <d:XAddrs>http://10.0.0.5:8000/onvif/device_service</d:XAddrs>\
            </d:ProbeMatches></s:Body>";
        let found = parse_matches(reply);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].endpoint, "urn:uuid:xyz");
        assert_eq!(found[0].name, None);
    }

    #[test]
    fn reads_several_cameras_in_one_reply() {
        let reply = "<d:ProbeMatches>\
            <d:ProbeMatch><a:Address>urn:uuid:one</a:Address>\
            <d:XAddrs>http://1.1.1.1/onvif/device_service</d:XAddrs></d:ProbeMatch>\
            <d:ProbeMatch><a:Address>urn:uuid:two</a:Address>\
            <d:XAddrs>http://2.2.2.2/onvif/device_service</d:XAddrs></d:ProbeMatch>\
            </d:ProbeMatches>";
        let found = parse_matches(reply);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].endpoint, "urn:uuid:one");
        assert_eq!(found[1].endpoint, "urn:uuid:two");
    }

    #[test]
    fn probe_asks_for_video_transmitters() {
        let probe = probe();
        assert!(probe.contains("/discovery/Probe"), "{probe}");
        assert!(probe.contains("NetworkVideoTransmitter"), "{probe}");
    }

    #[test]
    fn stream_uri_carries_the_rtsp_url() {
        let config = test_config();
        let (status, reply) = dispatch(
            "/onvif/media_service",
            "<s:Envelope><s:Body><trt:GetStreamUri/></s:Body></s:Envelope>",
            &config,
            [10, 0, 0, 5].into(),
        );
        assert_eq!(status, 200);
        assert!(reply.contains("<tt:Uri>rtsp://10.0.0.5:8554/live</tt:Uri>"), "{reply}");
    }

    #[test]
    fn unknown_operation_is_a_fault() {
        let config = test_config();
        let (status, reply) = dispatch(
            "/onvif/media_service",
            "<s:Envelope><s:Body><trt:GetSnapshotUri/></s:Body></s:Envelope>",
            &config,
            [10, 0, 0, 5].into(),
        );
        assert_eq!(status, 400);
        assert!(reply.contains("ter:ActionNotSupported"), "{reply}");
    }

    #[test]
    fn login_is_checked_except_for_the_clock() {
        let mut config = test_config();
        config.login = Some(Login::parse("admin:secret"));
        let clock = "<s:Envelope><s:Body><tds:GetSystemDateAndTime/></s:Body></s:Envelope>";
        assert_eq!(dispatch("/onvif/device_service", clock, &config, [10, 0, 0, 5].into()).0, 200);
        let profiles = "<s:Envelope><s:Body><trt:GetProfiles/></s:Body></s:Envelope>";
        assert_eq!(
            dispatch("/onvif/media_service", profiles, &config, [10, 0, 0, 5].into()).0,
            400
        );
    }

    #[test]
    fn plain_text_and_digest_logins_both_work() {
        let login = Login::parse("admin:secret");
        let plain = "<Security><UsernameToken><Username>admin</Username>\
            <Password Type=\"...#PasswordText\">secret</Password></UsernameToken></Security>";
        assert!(authorized(plain, &login));

        // base64(SHA1(nonce + created + password)), the way a client builds it.
        let nonce = [1u8, 2, 3, 4];
        let created = "2026-12-16T00:00:00Z";
        let mut hashed = nonce.to_vec();
        hashed.extend_from_slice(created.as_bytes());
        hashed.extend_from_slice(b"secret");
        let digest = base64(&sha1(&hashed));
        let request = format!(
            "<Security><UsernameToken><Username>admin</Username>\
             <Password Type=\"...#PasswordDigest\">{digest}</Password>\
             <Nonce>{}</Nonce><Created>{created}</Created></UsernameToken></Security>",
            base64(&nonce),
        );
        assert!(authorized(&request, &login));
        assert!(!authorized(&request.replace("admin", "guest"), &login));
    }
}
