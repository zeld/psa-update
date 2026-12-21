use std::path::Path;
use std::time::SystemTime;
use std::vec::Vec;

use futures_util::future::try_join_all;

use anyhow::{Context, Error, Result, anyhow};

use clap::{Arg, ArgAction, Command, crate_version};

use console::style;

use log::debug;

use reqwest::Client;

use indicatif::{DecimalBytes, MultiProgress};

mod disk;
mod download;
mod interact;
mod psa;

use psa::DownloadSource;

#[tokio::main]
async fn main() -> Result<(), Error> {
    env_logger::init();

    let mut map_info = "Sets the map to check for update. Supported maps:".to_string();
    for map in psa::MAPS {
        map_info = format!("{}\n - {}: {}", map_info, map.get_code(), map.get_name());
    }

    let matches = Command::new("PSA firmware update.")
        .version(crate_version!())
        .about("CLI alternative to Peugeot/Citroën/Opel/DS update applications for car infotainment system (NAC/RCC firmware and navigation maps), hopefully more robust. Supports for resume of downloads.")
        .arg(Arg::new("VIN")
            .help("Vehicle Identification Number (VIN) to check for update")
            .required(false)
            .index(1))
        .arg(Arg::new("map")
            .help(map_info)
            .required(false)
            .long("map")
            .action(ArgAction::Set))
        .arg(Arg::new("silent")
            .help("Sets silent (non-interactive) mode")
            .required(false)
            .long("silent")
            .action(ArgAction::SetTrue))
        .arg(Arg::new("download")
            .help("Automatically proceed with download of updates. Previous downloads will be resumed.")
            .required(false)
            .long("download")
            .action(ArgAction::SetTrue))
        .arg(Arg::new("extract")
            .help("Full path to location where to extract the update files (IMPORTANT: Should be the root of an EMPTY USB device formatted as FAT32)")
            .required(false)
            .long("extract")
            .action(ArgAction::Set))
        .arg(Arg::new("sequential-download")
            .help("Forces sequential download of updates. By default updates are downloaded concurrently.")
            .required(false)
            .long("sequential-download")
            .action(ArgAction::SetTrue))
        .arg(Arg::new("prefer-majestic")
            .help("Download firmware directly from Majestic instead of CloudFront. May fix \"Version not compatible with hardware\". Expect slower download.")
            .required(false)
            .long("prefer-majestic")
            .action(ArgAction::SetTrue))
        .get_matches();

    let interactive = !matches.get_flag("silent");
    let vin = matches.get_one::<String>("VIN").map(|s| s.to_uppercase());
    let vin_provided_as_arg = vin.is_some();
    let map = matches.get_one::<String>("map").map(|s| s.as_str());
    let download = matches.get_flag("download");
    let sequential_download = matches.get_flag("sequential-download");
    let prefer_majestic = matches.get_flag("prefer-majestic");
    let extract_location = matches.get_one::<String>("extract").map(|s| s.as_str());

    // Vin not provided on command line, asking interactively
    let vin = if !vin_provided_as_arg && interactive {
        interact::prompt("Please enter VIN").ok()
    } else {
        vin.map(|v| v.to_string())
    };
    if vin.is_none() {
        return Err(anyhow!("No VIN provided"));
    }
    let vin = vin.unwrap();

    let client = Client::builder()
        .user_agent(psa::USER_AGENT)
        .build()
        .context("Failed to create HTTP client")?;
    let device_info = psa::request_device_information(&client, &vin).await?;
    let is_nac = device_info
        .devices
        .map(|l| l.iter().any(|d| d.ecu_type.contains("NAC")))
        .unwrap_or(false);

    // Maps not provided on command line, asking interactively for NAC
    let map = if map.is_none() && is_nac && interactive {
        interact::select_map()?
    } else {
        map
    };

    println!(
        "\n{}\n",
        style("=== Step 1: Checking for available updates ===").cyan()
    );
    let update_response = psa::request_available_updates(&client, &vin, map).await?;

    if update_response.software.is_none() {
        println!("No update found");
        return Ok(());
    }

    let mut selected_updates: Vec<psa::SoftwareUpdate> = Vec::new();
    let mut total_update_size = 0_u64;

    let mut software_list: Vec<psa::Software> = update_response
        .software
        .expect("Expected at least a software in server response");

    // For NAC, let's sort in reverse order of software type to display firmware (ovip) first, then map (map)
    software_list.sort_by(|u1, u2| u2.software_type.cmp(&u1.software_type));

    for software in software_list {
        for update in &software.update {
            // An empty update can be sent by the server when there is no available update
            if !update.update_id.is_empty() {
                psa::print(&software, update);
                let do_download =
                    download || (interactive && interact::confirm("Download update?")?);
                if do_download {
                    let mut owned = update.clone();
                    if update.is_firmware()
                        && let Some(url) =
                            psa::resolve_majestic_url(&client, &update.update_url).await
                    {
                        let use_majestic = if interactive && !download {
                            interact::select_download_source()? == DownloadSource::Majestic
                        } else {
                            prefer_majestic
                        };
                        if use_majestic {
                            owned.update_url = url;
                        }
                    }
                    let update_size = match update.update_size.parse() {
                        Ok(size) => size,
                        Err(_) => {
                            debug!("Failed to parse update size: {}", update.update_size);
                            0
                        }
                    };
                    total_update_size += update_size;
                    selected_updates.push(owned);
                }
            }
        }
    }

    if selected_updates.is_empty() {
        println!("No update selected for download");
        return Ok(());
    }

    println!(
        "\n{}\n",
        style("=== Step 2: Downloading updates ===").cyan()
    );

    // Check available disk size
    let disk_space = disk::get_current_dir_available_space();
    if let Some(space) = disk_space
        && space < total_update_size
    {
        interact::warn(&format!(
            "Not enough space on disk to proceed with download. Available disk space in current directory: {}",
            DecimalBytes(space)
        ));
        if interactive && !(interact::confirm("Continue anyway?")?) {
            return Ok(());
        }
    }

    let multi_progress = MultiProgress::new();

    let downloaded_updates: Vec<psa::DownloadedUpdate> = if sequential_download {
        // Download sequentially
        let mut result: Vec<psa::DownloadedUpdate> = Vec::new();
        for update in selected_updates {
            result.push(psa::download_update(&client, &update, &multi_progress).await?);
        }
        result
    } else {
        // Download concurrently
        let downloads = selected_updates
            .iter()
            .map(|update| psa::download_update(&client, update, &multi_progress));
        try_join_all(downloads).await?
    };

    // Check signing certificates of downloaded files
    // Only NAC packages are signed; for RCC, scanning the whole TAR would find nothing
    if is_nac {
        for update in &downloaded_updates {
            match psa::firmware_cert_expiry(Path::new(&update.update_filename)) {
                Ok(expiry) if expiry.to_system_time() > SystemTime::now() => {
                    println!(
                        "  {}  {}",
                        update.update_filename,
                        style(format!("signer valid until {expiry}")).green()
                    );
                }
                Ok(expiry) => {
                    interact::warn(&format!(
                        "{}: signing certificate expired {expiry} — the car may reject this update",
                        update.update_filename
                    ));
                    if interactive && !interact::confirm("Continue anyway?")? {
                        return Ok(());
                    }
                }
                Err(e) => debug!(
                    "{}: cannot check signing certificate: {e:#}",
                    update.update_filename
                ),
            }
        }
    }

    // Extraction
    let mut extract_location = extract_location.map(str::to_string);
    if interactive && extract_location.is_none() {
        println!(
            "\n{}\n",
            style("=== Step 3: Extracting updates to USB ===").cyan()
        );
        if !interact::confirm(
            "To proceed to extraction of update(s), please insert an empty USB disk formatted as FAT32. Continue?",
        )? {
            return Ok(());
        }

        // Listing available disks for extraction
        // Since TARs are not compressed, their extracted size is roughly the same as the update size
        println!();
        disk::print_disks(total_update_size);
        println!();
        let location = interact::prompt(
            "Enter the full path to the USB drive root (e.g., D:\\ on Windows, /Volumes/USB on macOS, /media/usb on Linux) - Must be empty and formatted as FAT32",
        )?;
        if !location.is_empty() {
            extract_location = Some(location);
        }
    }

    match extract_location {
        Some(location) => {
            let destination_path = Path::new(&location);
            if !destination_path.is_dir() {
                return Err(anyhow!(
                    "Destination does not exist or is not a directory: {}",
                    destination_path.to_string_lossy()
                ));
            }
            for update in downloaded_updates {
                println!(
                    "\nExtracting update to {}...",
                    destination_path.to_string_lossy()
                );
                psa::extract_update(&update, destination_path)
                    .context("Failed to extract update")?;
            }
            println!("\n\n{}\n", style("=== Step 4: Updating the car ===").cyan());
            println!("To update the car infotainment system:");
            println!(" - Start the car and keep the engine running");
            println!(" - Insert the USB drive into the car USB port");
            println!(
                " - Follow the on-screen instructions. Update can take up to 30 minutes depending on the update size"
            );
            if is_nac {
                println!(
                    "\nFor more details, refer to vendor instructions. For example, for Peugeot NAC: https://web.archive.org/web/20220719220945/https://media-ct-ndp.peugeot.com/file/38/2/map-software-rcc-en.632382.pdf"
                );
            } else {
                println!(
                    "\nFor more details, refer to vendor instructions. For example, for Peugeot RCC: https://web.archive.org/web/20230602131011/https://media-ct-ndp.peugeot.com/file/38/0/map-software-nac-en.632380.pdf"
                );
            }
            println!("\nThe downloaded update files in the current directory can now be removed.");
        }
        None => {
            println!("No location, skipping extraction");
        }
    }

    Ok(())
}
