use crate::{download, ogn};
use reqwest_middleware::ClientWithMiddleware;

const DEVICES_URL: &str = "https://api.weglide.org/v1/device/download?j=1";

pub struct UserRef {
    pub id: u32,
    pub image: Option<String>,
    pub club: Option<ClubRef>,
}

pub struct ClubRef {
    pub id: u32,
    pub name: String,
}

/// Downloads the WeGlide device registry, which uses the OGN DDB format.
///
/// Fails when the download fails without a cached response, or when the
/// response isn't a DDB JSON document.
#[instrument(skip(client))]
pub async fn get_devices(client: &ClientWithMiddleware) -> anyhow::Result<Vec<ogn::Device>> {
    info!("Downloading WeGlide devices…");
    let contents =
        download::get_with_cache_fallback(client, "WeGlide devices", DEVICES_URL).await?;
    ogn::parse_ddb(&contents)
}
