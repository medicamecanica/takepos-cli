//! Non-secret settings only. No API key is ever written to disk: each cashier logs in with
//! their own Dolibarr API key and it lives in memory for the session.

use anyhow::{anyhow, Context, Result};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

/// How an advance payment (anticipo) / credit is applied to the current sale.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdvanceMode {
    /// Extra (negative) line on the draft invoice: POST /invoices/{id}/usediscount/{discountid}
    Line,
    /// Applied as a payment on the validated invoice: POST /invoices/{id}/usecreditnote/{discountid}
    Payment,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Full API root, e.g. https://erp.example.com/api/index.php
    pub base_url: String,
    /// Dolibarr multicompany entity (sent as DOLAPIENTITY).
    pub entity: u32,
    /// TakePOS terminal number (invoice `pos_source`, cash control `posnumber`).
    pub terminal: String,
    /// Decimal places used to round and show money.
    pub decimals: u8,
    /// Monetary discounts are rounded to a multiple of this step (0 = no rounding).
    pub discount_step: f64,
    pub advance_mode: AdvanceMode,
    /// Print the receipt automatically when a sale is completed.
    pub auto_print: bool,
    /// Optional overrides used when the backend module cannot provide terminal settings.
    /// The bank/cash account is not here on purpose: each payment method takes the account the
    /// terminal pairs it with (GET /takeposext/terminals/{id}/bankaccounts).
    pub default_customer_id: Option<i64>,
    pub default_warehouse_id: Option<i64>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: String::new(),
            entity: 1,
            terminal: "1".to_string(),
            decimals: 2,
            discount_step: 100.0,
            advance_mode: AdvanceMode::Line,
            auto_print: true,
            default_customer_id: None,
            default_warehouse_id: None,
        }
    }
}

fn config_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("co", "Medicamecanica", "takepos-tui").ok_or_else(|| anyhow!("cannot resolve config directory"))?;
    Ok(dirs.config_dir().join("config.toml"))
}

impl Config {
    pub fn load() -> Result<Option<Config>> {
        let path = config_path()?;
        if !path.exists() {
            return Ok(None);
        }
        let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        Ok(Some(toml::from_str(&text).context("invalid config.toml")?))
    }

    pub fn save(&self) -> Result<()> {
        let path = config_path()?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&path, toml::to_string_pretty(self)?)?;
        Ok(())
    }
}
