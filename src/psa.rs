use std::fmt;
use std::fs;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::str;

use serde::{Deserialize, Serialize};

use log::debug;

use anyhow::{Context, Error, Result, anyhow};

use console::Style;

use indicatif::{DecimalBytes, MultiProgress};

use tar::Archive;

use reqwest::Client;
use reqwest::redirect::Policy as RedirectPolicy;

use crate::download;
use crate::interact;

// User agent required by the CloudFront proxy
pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

// The PSA API answers with "Connection: close" and no Content-Length, then drops
// the TCP connection without sending a TLS close_notify. With OpenSSL >= 3.0 that
// surfaces as an "unexpected eof while reading" error from reqwest while the body
// is read, even though the full body was received. reqwest cannot set
// SSL_OP_IGNORE_UNEXPECTED_EOF on its native-tls connector, so for responses whose
// body is framed by connection close (no Content-Length / Transfer-Encoding) the
// trailing "unexpected eof" error is treated as end-of-body.
fn is_unexpected_eof(err: &reqwest::Error) -> bool {
    let mut source: &dyn std::error::Error = err;
    loop {
        if source.to_string().contains("unexpected eof") {
            return true;
        }
        match source.source() {
            Some(s) => source = s,
            None => return false,
        }
    }
}

async fn read_body(response: reqwest::Response) -> Result<String, Error> {
    use futures_util::StreamExt;

    let eof_framed = response.headers().get(reqwest::header::CONTENT_LENGTH).is_none()
        && response
            .headers()
            .get(reqwest::header::TRANSFER_ENCODING)
            .is_none();

    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        match chunk {
            Ok(chunk) => body.extend_from_slice(&chunk),
            Err(err) if eof_framed && is_unexpected_eof(&err) => break,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

// URL to query vehicle device: NAC or RCC
const DEVICE_URL: &str = "https://api.groupe-psa.com/applications/majesticf/v1/devices/{VIN}?client_id=20a4cf7c-f5fb-41d5-9175-a6e23b9880e5";

// URL to query for firmware/map updates. The client_id below was extracted from the official Peugeot Update software
const UPDATE_URL: &str = "https://api.groupe-psa.com/applications/majesticf/v1/getAvailableUpdate?client_id=20a4cf7c-f5fb-41d5-9175-a6e23b9880e5";

pub struct Map<'a> {
    code: &'a str,
    name: &'a str,
}

impl<'a> Map<'a> {
    pub fn get_name(&self) -> &str {
        self.name
    }
    pub fn get_code(&self) -> &str {
        self.code
    }
}

// List of maps sorted by name
pub const MAPS: &[Map] = &[
    Map {
        code: "afr",
        name: "Africa",
    },
    Map {
        code: "alg",
        name: "Algeria",
    },
    Map {
        code: "asia",
        name: "Asia",
    },
    Map {
        code: "eur",
        name: "Europe",
    },
    Map {
        code: "isr",
        name: "Israel",
    },
    Map {
        code: "latam",
        name: "Latin America",
    },
    Map {
        code: "latam-chile",
        name: "Latin America Chile",
    },
    Map {
        code: "mea",
        name: "Middle East",
    },
    Map {
        code: "oce",
        name: "Oceania",
    },
    Map {
        code: "russia",
        name: "Russia",
    },
    Map {
        code: "taiwan",
        name: "Taiwan",
    },
];

/*
Sample device response: {"vin":"xxx","requestDate":"2022-09-24T14:05:03+0200","devices":[{"ecuType":"NAC_EUR_WAVE2"}]}
 */
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceResponse {
    pub vin: String,
    #[serde(rename = "requestDate")]
    pub request_date: Option<String>,
    pub devices: Option<Vec<Device>>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Device {
    #[serde(rename = "ecuType")]
    pub ecu_type: String,
}

/*
Sample response:
{
    "requestResult": "OK",
    "installerURL": "https://majestic.mpsa.com/mjf00-web/rest/UpdateDownload?updateId\u003d000000001570806588\u0026uin\u003d00000000000000000000\u0026type\u003dfw",
    "vin": "xxx",
    "software": [{
        "softwareType": "map-eur",
        "updateRequestResult": "OK",
        "currentSoftwareVersion": "14.0.0-r0",
        "update": [{
            "updateId": "002315011610132966",
            "updateSize": "9875589120",
            "updateVersion": "20.0.0-r0",
            "updateDate": "2021-02-07 11:47:22.0",
            "updateURL": "http://download.tomtom.com/OEM/PSA/MAP/PSA_map-eur_20.0.0-r0-NAC_EUR_WAVE2.tar",
            "licenseURL": ""
        }]
    }, {
        "softwareType": "ovip-int-firmware-version",
        "updateRequestResult": "OK",
        "currentSoftwareVersion": "21.07.67.32_NAC-r0",
        "update": [{
            "updateId": "001315031613548831",
            "updateSize": "2730659840",
            "updateVersion": "21.08.87.32_NAC-r1",
            "updateDate": "2021-04-19 17:38:57.0",
            "updateURL": "https://majestic-web.mpsa.com/mjf00-web/rest/UpdateDownload?updateId\u003d001315031613548831\u0026uin\u003d0D011C0939D4EE8027F4\u0026type\u003dfw",
            "licenseURL": "https://majestic-web.mpsa.com/mjf00-web/rest/LicenseDownload?mediaVersion\u003d001315031613548831\u0026uin\u003d0D011C0939D4EE8027F4"
        }]
    }]
}
*/

#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateResponse {
    #[serde(rename = "requestResult")]
    pub request_result: String,
    #[serde(rename = "installerURL")]
    pub installer_url: Option<String>,
    pub vin: String,
    pub software: Option<Vec<Software>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Software {
    #[serde(rename = "softwareType")]
    pub software_type: String,
    #[serde(rename = "updateRequestResult")]
    pub update_request_result: String,
    #[serde(rename = "currentSoftwareVersion")]
    pub current_software_version: String,
    pub update: Vec<SoftwareUpdate>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct SoftwareUpdate {
    #[serde(rename = "updateId")]
    pub update_id: String,
    #[serde(rename = "updateSize")]
    pub update_size: String,
    #[serde(rename = "updateVersion")]
    pub update_version: String,
    #[serde(rename = "updateDate")]
    pub update_date: String,
    #[serde(rename = "updateURL")]
    pub update_url: String,
    #[serde(rename = "licenseURL")]
    pub license_url: String,
}

impl SoftwareUpdate {
    // Firmware updates go through the Majestic UpdateDownload endpoint (and may redirect to CloudFront).
    // Map updates come directly from TomTom's CDN and are not affected by the CloudFront issue.
    pub fn is_firmware(&self) -> bool {
        self.update_url.contains("UpdateDownload")
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DownloadSource {
    CloudFront,
    Majestic,
}

impl fmt::Display for DownloadSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DownloadSource::CloudFront => write!(f, "CloudFront (faster)"),
            DownloadSource::Majestic => write!(
                f,
                "Majestic direct (slower, may fix \"Version not compatible with hardware\")"
            ),
        }
    }
}

#[derive(Debug)]
pub struct DownloadedUpdate {
    pub license_filename: Option<String>,
    pub update_filename: String,
}

pub fn print(software: &Software, update: &SoftwareUpdate) {
    let cyan = Style::new().cyan();
    let software_type = if software.software_type.starts_with("map") {
        "Map "
    } else {
        "Firmware"
    };
    println!(
        "Update available - Type: {:<9} Version: {}",
        cyan.apply_to(software_type),
        cyan.apply_to(&update.update_version)
    );

    let update_size = match update.update_size.parse() {
        Ok(size) => Some(size),
        Err(_) => {
            debug!("Failed to parse update size: {}", update.update_size);
            None
        }
    };
    let update_size_formatted = update_size
        .map(|s| DecimalBytes(s).to_string())
        .unwrap_or_else(|| "?".to_string());
    println!(
        "                   Size: {:<9} Release date: {}",
        cyan.apply_to(update_size_formatted),
        cyan.apply_to(&update.update_date)
    );

    println!(
        "                   URL: {}",
        cyan.apply_to(&update.update_url)
    );
    if !update.license_url.is_empty() {
        println!(
            "                   License URL: {}",
            cyan.apply_to(&update.license_url)
        );
    }
}

pub async fn request_device_information(
    client: &Client,
    vin: &str,
) -> Result<DeviceResponse, Error> {
    let request = client
        .get(DEVICE_URL.replace("{VIN}", vin))
        .header("Content-type", "application/json")
        .build()
        .context("Failed to build update request")?;

    debug!("Sending request {request:?}");
    let response = client.execute(request).await?;
    debug!("Received response {response:?}");

    if response.status() == 400 {
        return Err(anyhow!(
            "Failed to retrieve device information, make sure the VIN {} is correct.",
            vin
        ));
    }
    if response.status() == 404 {
        return Err(anyhow!(
            "Device not found, make sure the VIN {} is correct.",
            vin
        ));
    }
    if response.status().is_server_error() {
        return Err(anyhow!(
            "Received error from server when requesting device information: {}",
            response.status()
        ));
    }

    let response_text = read_body(response).await?;
    debug!("Received response body {response_text}");

    let device_response: DeviceResponse = serde_json::from_str(&response_text)
        .with_context(|| format!("Failed to parse device information: {response_text}"))?;

    Ok(device_response)
}

pub async fn request_available_updates(
    client: &Client,
    vin: &str,
    map: Option<&str>,
) -> Result<UpdateResponse, Error> {
    // Body for firmware update request. Available software types are
    // - rcc-firmware: Firmware update for Bosch RCC (Radio Couleur Connectée)
    // - ovip-int-firmware-version: Firmware update for Continental NAC (Navigation Audio Connectée)
    // - aio-firmware: Firmware update for Continental NAC AIO (All In One) - Used outside Europe (South America)
    // - for NAC maps: map-afr, map-alg, map-asia, map-eur, map-isr, map-latam, map-latam-chile, map-mea, map-oce, map-russia, map-taiwan
    let body = if let Some(map_name) = map {
        serde_json::json!({
            "vin": vin,
            "softwareTypes": [
                { "softwareType": "ovip-int-firmware-version" },
                { "softwareType": "ovip-int-firmware-nac-dpca" },
                { "softwareType": "ovip-int-firmware-nac-capsa" },
                { "softwareType": "ovip-int-firmware-nac-aio-latam" },
                { "softwareType": "rcc-firmware" },
                { "softwareType": "ovip-int-firmware-rcc-dpca" },
                { "softwareType": "ovip-int-firmware-rcc-capsa" },
                { "softwareType": "ovip-int-firmware-rcc-aio-latam" },
                { "softwareType": "aio-firmware" },
                { "softwareType": format!("map-{}", map_name) }
            ]
        })
    } else {
        serde_json::json!({
            "vin": vin,
            "softwareTypes": [
                { "softwareType": "ovip-int-firmware-version" },
                { "softwareType": "ovip-int-firmware-nac-dpca" },
                { "softwareType": "ovip-int-firmware-nac-capsa" },
                { "softwareType": "ovip-int-firmware-nac-aio-latam" },
                { "softwareType": "rcc-firmware" },
                { "softwareType": "ovip-int-firmware-rcc-dpca" },
                { "softwareType": "ovip-int-firmware-rcc-capsa" },
                { "softwareType": "ovip-int-firmware-rcc-aio-latam" },
                { "softwareType": "aio-firmware" },
            ]
        })
    };

    let body_as_text = body.to_string();

    let request = client
        .post(UPDATE_URL)
        .header("Content-type", "application/json")
        .body(body_as_text)
        .build()
        .context("Failed to build update request")?;

    debug!("Sending request {request:?} with body {body:?}");
    let response = client.execute(request).await?;
    debug!("Received response {response:?}");

    if response.status().is_server_error() {
        return Err(anyhow!(
            "Received error from server when requesting updates: {}",
            response.status()
        ));
    }

    let response_text = read_body(response).await?;
    debug!("Received response body {response_text}");

    let update_response: UpdateResponse = serde_json::from_str(&response_text)
        .with_context(|| format!("Failed to parse response: {response_text}"))?;

    if update_response.request_result != "OK" {
        Err(anyhow!(
            "Failed to retrieve available updates, received an error from server: {}",
            update_response.request_result
        ))
    } else {
        Ok(update_response)
    }
}

// Stellantis redirects firmware downloads (303) to CloudFront, which can serve files
// with an invalid signature. The same file is accessible directly on Majestic.
const MAJESTIC_DIRECT_BASE: &str = "https://majestic-web.mpsa.com/nas/eu/mjb00/PSA/mjbsu/";

fn is_cloudfront_url(url: &str) -> bool {
    url.contains(".cloudfront.net")
}

// Probes url for a CloudFront redirect; if found, rewrites it to the Majestic direct path.
async fn resolve_firmware_url(url: &str) -> Option<String> {
    let probe_client = Client::builder()
        .redirect(RedirectPolicy::none())
        .user_agent(USER_AGENT)
        .build()
        .ok()?;

    debug!("Probing for CloudFront redirect: {url}");
    let response = probe_client.get(url).send().await.ok()?;

    if !response.status().is_redirection() {
        debug!("No redirect detected for {url}");
        return None;
    }

    let location = response
        .headers()
        .get("location")
        .and_then(|v| v.to_str().ok())?;

    debug!("Redirect target: {location}");

    if !is_cloudfront_url(location) {
        debug!("Redirect is not CloudFront, Majestic not applicable");
        return None;
    }

    // Rewrite:  https://[hash].cloudfront.net/.../<filename>
    //        -> https://majestic-web.mpsa.com/nas/eu/mjb00/PSA/mjbsu/<filename>
    let filename = location.rsplit('/').next().filter(|s| !s.is_empty())?;
    let direct_url = format!("{MAJESTIC_DIRECT_BASE}{filename}");

    debug!("Rewritten url: {direct_url}");
    Some(direct_url)
}

// Checks if the Majestic direct download is available for the given firmware URL.
// Returns the Majestic URL if available, None otherwise.
pub async fn resolve_majestic_url(client: &Client, update_url: &str) -> Option<String> {
    let majestic_url = resolve_firmware_url(update_url).await?;
    let status = client.head(&majestic_url).send().await.ok()?.status();
    status.is_success().then_some(majestic_url)
}

pub async fn download_update(
    client: &Client,
    software_update: &SoftwareUpdate,
    multi_progress: &MultiProgress,
) -> Result<DownloadedUpdate, Error> {
    debug!("Downloading update {software_update:?}");
    let license_filename = if software_update.license_url.is_empty() {
        None
    } else {
        Some(
            download::download_file(
                client,
                &software_update.license_url,
                None,
                multi_progress,
                false,
            )
            .await?,
        )
    };

    // If the URL points to the Majestic direct path, use a distinct local filename
    // to avoid mixing bytes from a previous CloudFront download.
    let local_filename = software_update
        .update_url
        .starts_with(MAJESTIC_DIRECT_BASE)
        .then(|| {
            software_update
                .update_url
                .rsplit('/')
                .next()
                .map(|n| n.replacen(".tar", "-majestic.tar", 1))
        })
        .flatten();

    let update_filename = download::download_file(
        client,
        &software_update.update_url,
        local_filename.as_deref(),
        multi_progress,
        true,
    )
    .await?;
    Ok(DownloadedUpdate {
        license_filename,
        update_filename,
    })
}

// Extract firmware update to specified location
pub fn extract_update(update: &DownloadedUpdate, destination_path: &Path) -> Result<(), Error> {
    if let Some(license_filename) = &update.license_filename {
        debug!("Copying licence file");
        let licence_destination_path = destination_path.join("license");
        fs::create_dir(&licence_destination_path).with_context(|| {
            format!(
                "Failed to create directory {}",
                licence_destination_path.to_string_lossy()
            )
        })?;
        let licence_destination = licence_destination_path.join(license_filename);
        fs::copy(license_filename, licence_destination)?;
    }

    debug!("Extracting tar file");
    let tar_file = File::open(&update.update_filename)
        .with_context(|| format!("Failed to open firmware {}", update.update_filename))?;
    let tar_file_size = tar_file
        .metadata()
        .context("Failed to get tar file metadata")?
        .len();

    let progress_bar = interact::progress_bar(tar_file_size);
    progress_bar.set_message(update.update_filename.to_string()); // Triggers first draw

    // Use larger buffer (1MB) for reading tar file
    let buffered_reader = BufReader::with_capacity(1024 * 1024, tar_file);
    let mut progress_reader = progress_bar.wrap_read(buffered_reader);

    // Extract tar archive
    let mut ar = Archive::new(&mut progress_reader);
    ar.unpack(destination_path).with_context(|| {
        format!(
            "Failed to extract tar {} to {} ",
            update.update_filename,
            destination_path.to_string_lossy()
        )
    })?;
    progress_bar.finish();

    Ok(())
}
