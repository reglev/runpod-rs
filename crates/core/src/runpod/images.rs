//! Public pod templates, without environment variables or registry credentials.
use super::{Error, Runpod, catalog::Offer};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Template {
    pub id: String,
    pub name: String,
    pub image: String,
    pub disk: u32,
    pub official: bool,
    pub verified: bool,
    category: String,
    serverless: bool,
    gpu_compatibility: Compatibility,
    stats: Stats,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stats {
    deployers_last30_days: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Compatibility {
    min_vram_in_gb: Option<u32>,
    incompatible_gpu_type_ids: Vec<String>,
}

impl Template {
    pub fn supports(&self, offer: &Offer) -> bool {
        let vendor = if offer.id.starts_with("AMD") {
            "AMD"
        } else {
            "NVIDIA"
        };
        !self.serverless
            && self.category == vendor
            && !self.image.trim().is_empty()
            && !self
                .gpu_compatibility
                .incompatible_gpu_type_ids
                .contains(&offer.id)
            && self
                .gpu_compatibility
                .min_vram_in_gb
                .is_none_or(|min| offer.memory >= min)
    }

    pub fn matches(&self, query: &str) -> bool {
        let haystack = format!("{} {} {}", self.name, self.image, self.id).to_lowercase();
        query
            .to_lowercase()
            .split_whitespace()
            .all(|word| haystack.contains(word))
    }
}

impl Runpod {
    /// Return the curated catalog first. Community results are requested explicitly.
    pub async fn templates(&self, community: bool) -> Result<Vec<Template>, Error> {
        let mut templates = if community {
            let page: super::Page<Template> = self
                .get(
                    "catalog/templates?source=community&product=POD&limit=100",
                    None,
                )
                .await?;
            page.items
        } else {
            let (mut official, verified) = tokio::try_join!(
                self.list::<Template>("catalog/templates?source=official&product=POD&limit=100"),
                self.list::<Template>("catalog/templates?source=verified&product=POD&limit=100")
            )?;
            official.extend(verified);
            official
        };
        templates.sort_by_key(|t| std::cmp::Reverse(t.stats.deployers_last30_days));
        Ok(templates)
    }
}
