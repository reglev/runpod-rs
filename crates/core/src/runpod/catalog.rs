//! GPU stock is scoped to an exact cloud, GPU count and product.
use super::{Error, Runpod};
use serde::Deserialize;
use std::fmt;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Cloud {
    #[default]
    Secure,
    Community,
}

impl Cloud {
    pub fn code(self) -> &'static str {
        match self {
            Self::Secure => "SECURE",
            Self::Community => "COMMUNITY",
        }
    }
}

impl fmt::Display for Cloud {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}

#[derive(Debug, Clone, Copy, PartialOrd, Ord, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Stock {
    None,
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Location {
    pub id: String,
    pub name: String,
    pub availability: Stock,
}

#[derive(Debug, Deserialize)]
struct Prices {
    secure: f64,
    community: f64,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    id: String,
    name: String,
    memory: u32,
    price: Prices,
    availability: Stock,
    #[serde(default)]
    data_centers: Vec<Location>,
}

#[derive(Deserialize)]
struct Models {
    gpus: Vec<Model>,
}

#[derive(Debug, Clone)]
pub struct Offer {
    pub id: String,
    pub name: String,
    pub memory: u32,
    pub location: Location,
    pub hourly: f64,
    pub cloud: Cloud,
    pub count: u32,
}

impl Models {
    fn offers(self, cloud: Cloud, count: u32) -> Vec<Offer> {
        let mut offers = Vec::new();
        for mut gpu in self.gpus {
            let unit = match cloud {
                Cloud::Secure => gpu.price.secure,
                Cloud::Community => gpu.price.community,
            };
            // Community offers can have stock without a published datacenter.
            if gpu.data_centers.is_empty() {
                gpu.data_centers.push(Location {
                    id: String::new(),
                    name: String::new(),
                    availability: gpu.availability,
                });
            }
            for location in gpu.data_centers {
                offers.push(Offer {
                    id: gpu.id.clone(),
                    name: gpu.name.clone(),
                    memory: gpu.memory,
                    location,
                    hourly: unit * f64::from(count),
                    cloud,
                    count,
                });
            }
        }
        offers
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Centers {
    data_centers: Vec<Center>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Center {
    pub id: String,
    pub name: String,
    pub network_volume_types: Vec<String>,
    network_volume_price: StoragePrices,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoragePrices {
    standard_per_gb_month: Option<f64>,
    high_performance_per_gb_month: Option<f64>,
}

impl Center {
    pub fn monthly_price(&self, tier: &str, size: u64) -> Option<f64> {
        let unit = match tier {
            "STANDARD" => self.network_volume_price.standard_per_gb_month,
            "HIGH_PERFORMANCE" => self.network_volume_price.high_performance_per_gb_month,
            _ => None,
        }?;
        Some(unit * size as f64)
    }
}

impl Runpod {
    pub async fn offers(&self, cloud: Cloud, count: u32) -> Result<Vec<Offer>, Error> {
        let path = format!(
            "catalog/gpus?include=AVAILABILITY&product=POD&cloud={}&count={count}",
            cloud.code()
        );
        Ok(self.get::<Models>(&path, None).await?.offers(cloud, count))
    }

    pub async fn centers(&self) -> Result<Vec<Center>, Error> {
        let mut centers = self
            .get::<Centers>("catalog/datacenters", None)
            .await?
            .data_centers;
        centers.retain(|dc| !dc.network_volume_types.is_empty());
        centers.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(centers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_and_list_price_use_the_requested_cloud_and_gpu_count() {
        let data = r#"{"gpus":[
            {"id":"A","name":"A","memory":48,"price":{"secure":1.5,"community":1.0},
             "availability":"HIGH","dataCenters":[{"name":"East","id":"DC-1","availability":"LOW"},{"name":"West","id":"DC-2","availability":"HIGH"}]},
            {"id":"B","name":"B","memory":24,"price":{"secure":0.8,"community":0.5},"availability":"MEDIUM"}
        ]}"#;
        let models = || serde_json::from_str::<Models>(data).unwrap();
        let secure = models().offers(Cloud::Secure, 2);
        assert_eq!(secure[0].location.availability, Stock::Low);
        assert_eq!(secure[1].location.id, "DC-2");
        assert_eq!(secure[0].hourly, 3.0);
        let community = models().offers(Cloud::Community, 1);
        assert_eq!(community[2].hourly, 0.5);
        assert!(community[2].location.id.is_empty());
        assert_eq!(community[2].location.availability, Stock::Medium);
    }
}
