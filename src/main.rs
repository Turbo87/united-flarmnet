#[macro_use]
extern crate tracing;

use crate::sanitize::{
    sanitize_record_for_lx, sanitize_record_for_tdb, sanitize_record_for_xcsoar,
};
use crate::serde::SerializableRecord;
use http_cache_reqwest::{Cache, CacheMode, HttpCache, RedbManager};
use reqwest_middleware::ClientBuilder;
use reqwest_retry::{policies::ExponentialBackoff, RetryTransientMiddleware};
use reqwest_tracing::TracingMiddleware;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs::File;
use std::io::BufWriter;
use std::path::PathBuf;
use tokio::join;
use tracing_subscriber::fmt::Subscriber;
use tracing_subscriber::EnvFilter;

mod download;
mod flarmnet;
mod ogn;
mod sanitize;
mod serde;
mod weglide;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    Subscriber::builder()
        .pretty()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let retry_policy = ExponentialBackoff::builder().build_with_max_retries(5);

    let user_agent = format!("{}/{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let client = reqwest::Client::builder().user_agent(&user_agent).build()?;
    let cache_manager = RedbManager::new("./http-cache.redb").map_err(anyhow::Error::from_boxed)?;
    let client = ClientBuilder::new(client)
        .with(TracingMiddleware::default())
        .with(RetryTransientMiddleware::new_with_policy(retry_policy))
        .with(Cache(HttpCache {
            mode: CacheMode::Default,
            manager: cache_manager,
            options: download::cache_options(),
        }))
        .build();

    let flarmnet_fut = flarmnet::get_flarmnet_file(&client);
    let ogn_fut = ogn::get_ddb(&client);
    let weglide_fut = weglide::get_devices(&client);

    let (flarmnet_file, ogn_ddb_records) = join!(flarmnet_fut, ogn_fut);
    let flarmnet_file = flarmnet_file?;
    let ogn_ddb_records = optional_devices("OGN devices", ogn_ddb_records);
    let weglide_devices = optional_devices("WeGlide devices", weglide_fut.await);

    let mut flarmnet_map: HashMap<_, _> = flarmnet_file
        .records
        .into_iter()
        .map(|record| (record.flarm_id.to_lowercase(), record))
        .collect();

    debug!(flarmnet_count = flarmnet_map.len());

    let mut ogn_map: HashMap<_, _> = ogn_ddb_records
        .into_iter()
        .map(|record| (record.device_id.to_lowercase(), record))
        .collect();

    debug!(ogn_count = ogn_map.len());

    let mut weglide_map: HashMap<_, _> = weglide_devices
        .into_iter()
        .map(|record| (record.device_id.to_lowercase(), record))
        .collect();

    debug!(weglide_count = weglide_map.len());

    info!("merging datasets…");

    let mut ids: HashSet<_> = flarmnet_map.keys().cloned().collect();
    ids.extend(ogn_map.keys().cloned());
    ids.extend(weglide_map.keys().cloned());

    let mut merged: Vec<_> = ids
        .into_iter()
        .filter_map(|id| {
            let flarmnet_record = flarmnet_map.remove(&id);
            let ogn_device = ogn_map.remove(&id);
            let weglide_device = weglide_map.remove(&id);
            merge(flarmnet_record, ogn_device, weglide_device)
        })
        .collect();

    info!("sorting result…");
    merged.sort_unstable_by_key(|a| u32::from_str_radix(&a.record.flarm_id, 16).unwrap());

    merged.iter_mut().for_each(|merged| {
        let record = &mut merged.record;
        if record.airfield == record.registration {
            record.airfield = "".to_string();
        }
    });

    info!("writing united.fln…");
    let path = PathBuf::from("united.fln");
    let file = File::create(path)?;
    let mut writer = ::flarmnet::xcsoar::Writer::new(BufWriter::new(file));

    let xcsoar_records = merged
        .iter()
        .filter_map(MergedRecord::xcsoar_record)
        .collect();
    let xcsoar_file = ::flarmnet::File {
        version: flarmnet_file.version,
        records: xcsoar_records,
    };
    writer.write(&xcsoar_file)?;

    info!("writing united-lx.fln…");
    let lx_path = PathBuf::from("united-lx.fln");
    let lx_file = File::create(lx_path)?;
    let mut lx_writer = ::flarmnet::lx::Writer::new(BufWriter::new(lx_file));

    let lx_records = merged
        .iter()
        .filter_map(|merged| sanitize_record_for_lx(&merged.record))
        .collect();
    let lx_file = ::flarmnet::File {
        version: flarmnet_file.version,
        records: lx_records,
    };
    lx_writer.write(&lx_file)?;

    info!("writing flarmnet.tdb…");
    let tdb_path = PathBuf::from("flarmnet.tdb");
    let tdb_file = File::create(tdb_path)?;
    let mut tdb_writer = ::flarmnet::tdb::Writer::new(BufWriter::new(tdb_file));

    let tdb_records = merged
        .iter()
        .filter_map(|merged| sanitize_record_for_tdb(&merged.record))
        .collect();
    let tdb_file = ::flarmnet::File {
        version: flarmnet_file.version,
        records: tdb_records,
    };
    tdb_writer.write(&tdb_file)?;

    info!("writing united.json…");
    let json_path = PathBuf::from("united.json");
    let json_file = File::create(json_path)?;
    let json_records: Vec<_> = merged
        .iter()
        .filter_map(|merged| SerializableRecord::from_record(&merged.record, merged.user.as_ref()))
        .collect();
    serde_json::to_writer(BufWriter::new(json_file), &json_records)?;

    Ok(())
}

fn optional_devices(source: &str, result: anyhow::Result<Vec<ogn::Device>>) -> Vec<ogn::Device> {
    result.unwrap_or_else(|error| {
        let message = format!("failed to fetch {source}: {error}");
        warn!("{message}");
        if env::var_os("GITHUB_ACTIONS").is_some() {
            println!("{}", github_warning(&message));
        }
        Vec::new()
    })
}

/// Formats `message` as a GitHub Actions workflow command that shows a warning
/// annotation on the run.
///
/// GitHub requires `%`, CR and LF in the message to be percent-encoded.
fn github_warning(message: &str) -> String {
    let message = message
        .replace('%', "%25")
        .replace('\r', "%0D")
        .replace('\n', "%0A");
    format!("::warning::{message}")
}

/// Registration field length of the XCSoar format, in characters.
const XCSOAR_REGISTRATION_LENGTH: usize = 7;

struct MergedRecord {
    record: ::flarmnet::Record,
    ogn_registration: Option<String>,
    user: Option<weglide::UserRef>,
}

impl MergedRecord {
    /// Returns the sanitized record for `united.fln`, or `None` if it has no data.
    ///
    /// A registration that doesn't fit the XCSoar format is replaced by the
    /// OGN registration of the same device, because the writer cuts off
    /// longer values. WeGlide adds dashes to registrations, which can push
    /// them past the limit while the OGN value of the same device fits.
    fn xcsoar_record(&self) -> Option<::flarmnet::Record> {
        let too_long = self.record.registration.chars().count() > XCSOAR_REGISTRATION_LENGTH;
        let registration = match &self.ogn_registration {
            Some(ogn) if too_long => ogn,
            _ => &self.record.registration,
        };
        let record = ::flarmnet::Record {
            registration: registration.clone(),
            ..self.record.clone()
        };
        sanitize_record_for_xcsoar(&record)
    }
}

fn merge(
    flarmnet_record: Option<::flarmnet::Record>,
    ogn_device: Option<ogn::Device>,
    weglide_device: Option<ogn::Device>,
) -> Option<MergedRecord> {
    let ogn_registration = ogn_device.as_ref().map(|it| it.registration.clone());
    let mut merged = weglide_device
        .or(ogn_device)
        .map(|it| it.into_flarmnet_record());

    merged = match (merged, flarmnet_record) {
        (None, None) => None,
        (Some(merged), None) => Some(merged),
        (None, Some(flarmnet_record)) => Some(flarmnet_record),
        (Some(mut merged), Some(flarmnet_record)) => {
            if merged.call_sign == flarmnet_record.call_sign {
                merged.pilot_name = flarmnet_record.pilot_name;
                merged.airfield = flarmnet_record.airfield;
                merged.frequency = flarmnet_record.frequency;

                if merged.registration.is_empty() {
                    merged.registration = flarmnet_record.registration;
                }

                if merged.plane_type.is_empty() {
                    merged.plane_type = flarmnet_record.plane_type;
                }
            }
            Some(merged)
        }
    };

    merged.map(|record| MergedRecord {
        record,
        ogn_registration,
        user: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;
    use serde_json::json;

    #[test]
    fn test_missing_devices_are_ignored() {
        let records = optional_devices("OGN devices", Err(anyhow!("OGN unavailable")));

        assert!(records.is_empty());
    }

    fn ogn_device(registration: &str, cn: &str) -> ogn::Device {
        serde_json::from_value(json!({
            "device_id": "ABCDEF",
            "aircraft_model": "ASK 21",
            "registration": registration,
            "cn": cn,
        }))
        .unwrap()
    }

    fn flarmnet_record(call_sign: &str) -> ::flarmnet::Record {
        ::flarmnet::Record {
            flarm_id: "ABCDEF".into(),
            pilot_name: "FlarmNet pilot".into(),
            airfield: "EDKA".into(),
            plane_type: "ASW 28".into(),
            registration: "D-9999".into(),
            call_sign: call_sign.into(),
            frequency: "123.450".into(),
        }
    }

    #[test]
    fn test_flarmnet_details_complete_matching_ogn_device() {
        let device = ogn_device("", "XY");
        let merged = merge(Some(flarmnet_record("XY")), Some(device), None).unwrap();

        assert_eq!(
            merged.record,
            ::flarmnet::Record {
                flarm_id: "ABCDEF".into(),
                pilot_name: "FlarmNet pilot".into(),
                airfield: "EDKA".into(),
                plane_type: "ASK 21".into(),
                registration: "D-9999".into(),
                call_sign: "XY".into(),
                frequency: "123.450".into(),
            }
        );
    }

    #[test]
    fn test_weglide_device_replaces_ogn_device() {
        let ogn = ogn_device("D1234", "ZZ");
        let weglide = ogn_device("D-1234", "XY");
        let merged = merge(Some(flarmnet_record("XY")), Some(ogn), Some(weglide)).unwrap();

        assert_eq!(
            merged.record,
            ::flarmnet::Record {
                flarm_id: "ABCDEF".into(),
                pilot_name: "FlarmNet pilot".into(),
                airfield: "EDKA".into(),
                plane_type: "ASK 21".into(),
                registration: "D-1234".into(),
                call_sign: "XY".into(),
                frequency: "123.450".into(),
            }
        );
    }

    #[test]
    fn test_flarmnet_details_skip_mismatched_ogn_device() {
        let device = ogn_device("D-1234", "XY");
        let merged = merge(Some(flarmnet_record("ZZ")), Some(device), None).unwrap();

        assert_eq!(
            merged.record,
            ::flarmnet::Record {
                flarm_id: "ABCDEF".into(),
                pilot_name: "".into(),
                airfield: "".into(),
                plane_type: "ASK 21".into(),
                registration: "D-1234".into(),
                call_sign: "XY".into(),
                frequency: "".into(),
            }
        );
    }

    #[test]
    fn test_xcsoar_record_uses_ogn_registration_when_weglide_registration_is_too_long() {
        let ogn = ogn_device("OKDUG45", "XY");
        let weglide = ogn_device("OK-DUG45", "XY");
        let merged = merge(None, Some(ogn), Some(weglide)).unwrap();

        assert_eq!(merged.record.registration, "OK-DUG45");
        assert_eq!(merged.xcsoar_record().unwrap().registration, "OKDUG45");
    }

    #[test]
    fn test_xcsoar_record_keeps_weglide_registration_that_fits() {
        let ogn = ogn_device("D1234", "XY");
        let weglide = ogn_device("D-1234", "XY");
        let merged = merge(None, Some(ogn), Some(weglide)).unwrap();

        assert_eq!(merged.xcsoar_record().unwrap().registration, "D-1234");
    }

    #[test]
    fn test_github_warning_escapes_message() {
        assert_eq!(
            github_warning("100% failed\r\nretry"),
            "::warning::100%25 failed%0D%0Aretry"
        );
    }
}
