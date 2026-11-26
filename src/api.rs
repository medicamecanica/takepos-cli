//! Blocking client for the Dolibarr REST API (swagger.json) plus the optional `takeposext`
//! backend module (terminals, printing, exact monetary discounts, cash control, reports).
//! Exact JSON field names are documented in FIELDS.md.
//!
//! Auth: DOLAPIKEY header (the logged-in cashier's own key). Entity: DOLAPIENTITY header.

use crate::config::Config;
use anyhow::{anyhow, Context, Result};
use reqwest::blocking::Client;
use reqwest::Method;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{json, Value};
use std::cell::Cell;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ---------- rounding (decimal precision comes from config) ----------

static DECIMALS: AtomicU8 = AtomicU8::new(2);

pub fn set_decimals(d: u8) {
    DECIMALS.store(d.min(6), Ordering::Relaxed);
}

pub fn decimals() -> usize {
    DECIMALS.load(Ordering::Relaxed) as usize
}

/// Round to the configured money precision.
pub fn rd(x: f64) -> f64 {
    let f = 10f64.powi(decimals() as i32);
    (x * f).round() / f
}

// ---------- JSON helpers (Dolibarr returns most numbers as strings) ----------

pub fn vs(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

pub fn vf(v: &Value, k: &str) -> f64 {
    v.get(k).map(num_of).unwrap_or(0.0)
}

pub fn vi(v: &Value, k: &str) -> i64 {
    match v.get(k) {
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::Bool(b)) => *b as i64,
        _ => 0,
    }
}

pub fn num_of(v: &Value) -> f64 {
    match v {
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn value_as_id(v: &Value) -> Result<i64> {
    match v {
        Value::Number(n) => n.as_i64().ok_or_else(|| anyhow!("unexpected id")),
        Value::String(s) => s.trim().parse().map_err(|_| anyhow!("unexpected id: {s}")),
        _ => Err(anyhow!("unexpected response: {v}")),
    }
}

pub fn now_ts() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Local midnight as unix timestamp (TakePOS: Invoice::create() needs a date with no hours).
pub fn day_start_ts() -> i64 {
    use chrono::{Local, TimeZone};
    let d = Local::now().date_naive().and_hms_opt(0, 0, 0).expect("midnight");
    Local.from_local_datetime(&d).earliest().map(|t| t.timestamp()).unwrap_or_else(now_ts)
}

/// Payment terms of an invoice as Dolibarr labels them (`cond_reglement_doc`, else the code).
pub fn invoice_terms(v: &Value) -> String {
    let doc = vs(v, "cond_reglement_doc");
    if doc.is_empty() {
        vs(v, "cond_reglement_code")
    } else {
        doc
    }
}

/// Due date (`date_lim_reglement`) as a unix timestamp; 0 when the invoice carries none.
pub fn invoice_due_ts(v: &Value) -> i64 {
    vi(v, "date_lim_reglement")
}

/// Strip characters that could break out of a Dolibarr `sqlfilters` literal.
fn sanitize(q: &str) -> String {
    q.chars().filter(|c| !matches!(c, '\'' | '"' | '%' | '\\' | '(' | ')' | ';')).collect::<String>().trim().to_string()
}

// ---------- domain types ----------

#[derive(Clone, Debug, Default)]
pub struct UserInfo {
    pub id: i64,
    pub name: String,
    /// users/info `admin` = 1
    pub admin: bool,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct Product {
    pub id: i64,
    pub reference: String,
    pub label: String,
    pub price_ht: f64,
    pub price_min_ht: f64,
    pub vat: f64,
    pub kind: i64,
    pub barcode: String,
    pub description: String,
    pub for_sale: bool,
    pub stock: Option<f64>,
}

impl Product {
    /// `level` = customer price level. Same rule as TakePOS: `multiprices[level]` when set.
    pub fn from_json(v: &Value, level: i64) -> Option<Product> {
        let id = vi(v, "id");
        if id == 0 {
            return None;
        }
        let lvl = level.max(1).to_string();
        let at = |key: &str| v.get(key).and_then(|m| m.get(&lvl)).map(num_of).unwrap_or(0.0);
        let mp = at("multiprices");
        let (price_ht, vat, min) = if mp > 0.0 {
            let mv = v.get("multiprices_tva_tx").and_then(|m| m.get(&lvl)).map(num_of);
            (mp, mv.unwrap_or_else(|| vf(v, "tva_tx")), at("multiprices_min"))
        } else {
            (vf(v, "price"), vf(v, "tva_tx"), vf(v, "price_min"))
        };
        Some(Product {
            id,
            reference: vs(v, "ref"),
            label: vs(v, "label"),
            price_ht,
            price_min_ht: min,
            vat,
            kind: vi(v, "type"),
            barcode: vs(v, "barcode"),
            description: vs(v, "description"),
            for_sale: vs(v, "status") != "0" && vs(v, "tosell") != "0",
            stock: v.get("stock_reel").map(|_| vf(v, "stock_reel")),
        })
    }

    pub fn price_ttc(&self) -> f64 {
        rd(self.price_ht * (1.0 + self.vat / 100.0))
    }
}

#[derive(Clone, Debug)]
pub struct SaleLine {
    pub product: Product,
    pub qty: f64,
    /// Customer default discount % (thirdparty `remise_percent`).
    pub discount_pct: f64,
    /// Monetary discount, tax included. When > 0 it replaces `discount_pct`.
    pub discount_amt: f64,
    /// Lines created with "duplicate" never merge with later scans of the same item.
    pub keep_separate: bool,
}

impl SaleLine {
    pub fn gross_ttc(&self) -> f64 {
        self.product.price_ht * (1.0 + self.product.vat / 100.0) * self.qty
    }
    /// Percent equivalent of the monetary discount (what Dolibarr stores in `remise_percent`).
    pub fn eff_pct(&self) -> f64 {
        if self.discount_amt > 0.0 {
            let g = self.gross_ttc();
            if g > 0.0 {
                return self.discount_amt * 100.0 / g;
            }
            return 0.0;
        }
        self.discount_pct
    }
    pub fn ttc(&self) -> f64 {
        if self.discount_amt > 0.0 {
            rd(self.gross_ttc() - self.discount_amt)
        } else {
            rd(self.gross_ttc() * (1.0 - self.discount_pct / 100.0))
        }
    }
    pub fn ht(&self) -> f64 {
        rd(self.ttc() / (1.0 + self.product.vat / 100.0))
    }
    pub fn tva(&self) -> f64 {
        rd(self.ttc() - self.ht())
    }
}

#[derive(Clone, Debug)]
pub struct Customer {
    pub id: i64,
    pub name: String,
    pub code: String,
    pub tax_id: String,
    pub remise_percent: f64,
    pub price_level: i64,
    /// `absolute_creditnote`: credit the thirdparty has available (advances + credit notes).
    pub credit: f64,
}

impl Customer {
    pub fn from_json(v: &Value) -> Option<Customer> {
        let id = vi(v, "id");
        if id == 0 {
            return None;
        }
        let mut name = vs(v, "name");
        if name.is_empty() {
            name = vs(v, "nom");
        }
        Some(Customer {
            id,
            name,
            code: vs(v, "code_client"),
            tax_id: vs(v, "idprof1"),
            remise_percent: vf(v, "remise_percent"),
            price_level: vi(v, "price_level").max(1),
            credit: vf(v, "absolute_creditnote"),
        })
    }
}

/// An available fixed-amount credit of a thirdparty (advance payment or converted credit note).
#[derive(Clone, Debug)]
pub struct Credit {
    pub id: i64,
    pub amount_ttc: f64,
    pub reference: String,
    pub description: String,
}

impl Credit {
    pub fn from_json(v: &Value) -> Option<Credit> {
        let id = if vi(v, "rowid") != 0 { vi(v, "rowid") } else { vi(v, "id") };
        if id == 0 {
            return None;
        }
        Some(Credit { id, amount_ttc: vf(v, "amount_ttc"), reference: vs(v, "ref"), description: vs(v, "description") })
    }
}

/// A payment type of the terminal already paired with the bank/cash account it pays into.
#[derive(Clone, Debug)]
pub struct TerminalPayment {
    pub code: String,
    pub label: String,
    pub bank_id: i64,
    pub bank_label: String,
    /// Cash desk: the only kind of account that accepts more than the balance (change).
    pub cash: bool,
}

/// The two halves of a fixed-amount credit after asking the backend to split it.
#[derive(Clone, Debug)]
pub struct SplitDiscount {
    /// Part to apply now (the amount that was asked for).
    pub id: i64,
    pub amount_ttc: f64,
}

// ---------- client ----------

pub struct Api {
    http: Client,
    base: String,
    key: SecretString,
    entity: u32,
    level: Cell<i64>,
}

type Query<'a> = &'a [(&'a str, String)];

impl Api {
    pub fn new(cfg: &Config, key: SecretString) -> Result<Api> {
        let http = Client::builder().timeout(Duration::from_secs(20)).build()?;
        Ok(Api { http, base: cfg.base_url.trim_end_matches('/').to_string(), key, entity: cfg.entity, level: Cell::new(1) })
    }

    /// Same session key against another server/entity (used by the settings "test server").
    pub fn rebased(&self, cfg: &Config) -> Result<Api> {
        Api::new(cfg, SecretString::from(self.key.expose_secret().to_string()))
    }

    /// POST /login: exchanges user + password for the user's API token (DOLAPIKEY).
    /// `reset` is always 0 so the user's existing token is never regenerated or invalidated.
    /// The password only travels in the request body, and never over plain http (except localhost).
    pub fn request_token(cfg: &Config, login: &str, password: &str) -> Result<SecretString> {
        let base = cfg.base_url.trim_end_matches('/');
        let local = base.starts_with("http://localhost") || base.starts_with("http://127.0.0.1");
        if base.starts_with("http://") && !local {
            return Err(anyhow!("Por seguridad el inicio de sesión con contraseña requiere https://"));
        }
        if login.trim().is_empty() || password.is_empty() {
            return Err(anyhow!("Ingrese usuario y contraseña"));
        }
        let http = Client::builder().timeout(Duration::from_secs(20)).build()?;
        let body = json!({ "login": login.trim(), "password": password, "entity": cfg.entity.to_string(), "reset": 0 });
        let resp = http
            .post(format!("{base}/login"))
            .header("DOLAPIENTITY", cfg.entity.to_string())
            .header("Accept", "application/json")
            .json(&body)
            .send()
            .context("No se pudo conectar con el servidor")?;
        let status = resp.status();
        let text = resp.text().context("Respuesta ilegible")?;
        if matches!(status.as_u16(), 401 | 403) {
            return Err(anyhow!("Usuario o contraseña incorrectos"));
        }
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.pointer("/error/message").and_then(|m| m.as_str()).map(String::from))
                .unwrap_or_default();
            return Err(anyhow!("HTTP {}: {}", status.as_u16(), msg.chars().take(160).collect::<String>()));
        }
        let v: Value = serde_json::from_str(&text).context("La respuesta de /login no es JSON")?;
        let token = v
            .pointer("/success/token")
            .and_then(|t| t.as_str())
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("El servidor no devolvió token (¿el usuario tiene acceso a la API?)"))?;
        Ok(SecretString::from(token.to_string()))
    }

    pub fn set_price_level(&self, level: i64) {
        self.level.set(level.max(1));
    }

    /// Low-level call. Ok(None) = HTTP 404 (Dolibarr also answers 404 for empty lists).
    pub fn call(&self, m: Method, path: &str, query: Query, body: Option<&Value>) -> Result<Option<Value>> {
        let mut rb = self
            .http
            .request(m, format!("{}{}", self.base, path))
            .header("DOLAPIKEY", self.key.expose_secret())
            .header("DOLAPIENTITY", self.entity.to_string())
            .header("Accept", "application/json");
        if !query.is_empty() {
            rb = rb.query(query);
        }
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let resp = rb.send().context("No se pudo conectar con el servidor")?;
        let status = resp.status();
        let text = resp.text().context("Respuesta ilegible")?;
        if status.as_u16() == 404 {
            return Ok(None);
        }
        if !status.is_success() {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| v.pointer("/error/message").and_then(|m| m.as_str()).map(String::from))
                .unwrap_or(text);
            let msg: String = msg.chars().take(240).collect();
            return Err(anyhow!("HTTP {}: {}", status.as_u16(), msg));
        }
        if text.trim().is_empty() {
            return Ok(Some(Value::Null));
        }
        Ok(Some(serde_json::from_str(&text).context("La respuesta no es JSON")?))
    }

    fn get(&self, path: &str, query: Query) -> Result<Option<Value>> {
        self.call(Method::GET, path, query, None)
    }

    fn need(&self, v: Option<Value>, what: &str) -> Result<Value> {
        v.ok_or_else(|| anyhow!("{what}: no encontrado (404)"))
    }

    fn list(&self, path: &str, query: Query) -> Result<Vec<Value>> {
        Ok(match self.get(path, query)? {
            Some(Value::Array(a)) => a,
            _ => vec![],
        })
    }

    // ----- session -----

    pub fn status(&self) -> Result<String> {
        let v = self.need(self.get("/status", &[])?, "/status")?;
        Ok(v.pointer("/success/dolibarr_version").and_then(|x| x.as_str()).unwrap_or("?").to_string())
    }

    pub fn user_info(&self) -> Result<UserInfo> {
        let v = self.need(self.get("/users/info", &[])?, "/users/info")?;
        let full = format!("{} {}", vs(&v, "firstname"), vs(&v, "lastname")).trim().to_string();
        Ok(UserInfo { id: vi(&v, "id"), name: if full.is_empty() { vs(&v, "login") } else { full }, admin: vi(&v, "admin") == 1 })
    }

    // ----- products -----

    fn prod(&self, v: Option<Value>) -> Option<Product> {
        let lvl = self.level.get();
        v.as_ref().and_then(|x| Product::from_json(x, lvl))
    }

    pub fn product_by_barcode(&self, b: &str) -> Result<Option<Product>> {
        Ok(self.prod(self.get(&format!("/products/barcode/{}", urlencoding::encode(b)), &[])?))
    }

    pub fn product_by_ref(&self, r: &str) -> Result<Option<Product>> {
        Ok(self.prod(self.get(&format!("/products/ref/{}", urlencoding::encode(r)), &[])?))
    }

    pub fn product_by_id(&self, id: i64, with_stock: bool) -> Result<Option<Product>> {
        let q = [("includestockdata", if with_stock { "1" } else { "0" }.to_string())];
        Ok(self.prod(self.get(&format!("/products/{id}"), &q)?))
    }

    /// Text search over ref, label and barcode (like TakePOS), with stock data for the list.
    pub fn search_products(&self, q: &str) -> Result<Vec<Product>> {
        let q = sanitize(q);
        if q.is_empty() {
            return Ok(vec![]);
        }
        let filter = format!("((t.ref:like:'%{q}%') or (t.label:like:'%{q}%') or (t.barcode:like:'%{q}%')) and (t.tosell:=:1)");
        let query = [
            ("sqlfilters", filter),
            ("limit", "30".to_string()),
            ("sortfield", "t.ref".to_string()),
            ("sortorder", "ASC".to_string()),
            ("includestockdata", "1".to_string()),
        ];
        let lvl = self.level.get();
        Ok(self.list("/products", &query)?.iter().filter_map(|v| Product::from_json(v, lvl)).collect())
    }

    // ----- thirdparties -----

    pub fn thirdparty(&self, id: i64) -> Result<Option<Customer>> {
        Ok(self.get(&format!("/thirdparties/{id}"), &[])?.as_ref().and_then(Customer::from_json))
    }

    pub fn thirdparty_by_barcode(&self, b: &str) -> Result<Option<Customer>> {
        Ok(self.get(&format!("/thirdparties/barcode/{}", urlencoding::encode(b)), &[])?.as_ref().and_then(Customer::from_json))
    }

    pub fn search_customers(&self, q: &str) -> Result<Vec<Customer>> {
        let q = sanitize(q);
        let filter = format!("((t.nom:like:'%{q}%') or (t.name_alias:like:'%{q}%') or (t.code_client:like:'%{q}%') or (t.siren:like:'%{q}%'))");
        let query = [
            ("mode", "1".to_string()),
            ("sqlfilters", filter),
            ("limit", "30".to_string()),
            ("sortfield", "t.nom".to_string()),
            ("sortorder", "ASC".to_string()),
        ];
        Ok(self.list("/thirdparties", &query)?.iter().filter_map(Customer::from_json).collect())
    }

    pub fn create_customer(&self, name: &str) -> Result<Customer> {
        let body = json!({ "name": name, "client": 1, "code_client": "auto" });
        let v = self.need(self.call(Method::POST, "/thirdparties", &[], Some(&body))?, "thirdparties")?;
        Ok(Customer { id: value_as_id(&v)?, name: name.to_string(), code: String::new(), tax_id: String::new(), remise_percent: 0.0, price_level: 1, credit: 0.0 })
    }

    /// Available credits (advances and converted credit notes): fixed-amount discounts.
    pub fn credits(&self, socid: i64) -> Result<Vec<Credit>> {
        let q = [("filter", "available".to_string())];
        Ok(self.list(&format!("/thirdparties/{socid}/fixedamountdiscounts"), &q)?.iter().filter_map(Credit::from_json).collect())
    }

    // ----- invoices -----

    /// Header fields TakePOS sets: socid, date (no hours), module_source, pos_source.
    pub fn invoice_body(socid: i64, kind: i64, terminal: &str, note: &str, source: Option<i64>) -> Value {
        let mut b = json!({
            "socid": socid,
            "type": kind,
            "date": day_start_ts(),
            "module_source": "takepos",
            "pos_source": terminal,
            "note_private": note
        });
        if let Some(s) = source {
            b["fk_facture_source"] = json!(s);
        }
        b
    }

    pub fn create_invoice(&self, body: &Value) -> Result<i64> {
        value_as_id(&self.need(self.call(Method::POST, "/invoices", &[], Some(body))?, "invoices")?)
    }

    pub fn sale_line_body(l: &SaleLine, with_pct: bool) -> Value {
        json!({
            "fk_product": l.product.id,
            "desc": l.product.description,
            "qty": l.qty,
            "subprice": l.product.price_ht,
            "tva_tx": l.product.vat,
            "product_type": l.product.kind,
            "remise_percent": if with_pct { l.eff_pct() } else { 0.0 }
        })
    }

    /// POST /invoices/{id}/lines. Returns the new line id.
    pub fn add_line(&self, invoice_id: i64, body: &Value) -> Result<i64> {
        let v = self.need(self.call(Method::POST, &format!("/invoices/{invoice_id}/lines"), &[], Some(body))?, "factura")?;
        value_as_id(&v)
    }

    pub fn get_invoice(&self, id: i64) -> Result<Value> {
        self.need(self.get(&format!("/invoices/{id}"), &[])?, &format!("factura {id}"))
    }

    pub fn invoice_by_ref(&self, r: &str) -> Result<Option<Value>> {
        self.get(&format!("/invoices/ref/{}", urlencoding::encode(r)), &[])
    }

    pub fn delete_invoice(&self, id: i64) -> Result<()> {
        self.call(Method::DELETE, &format!("/invoices/{id}"), &[], None)?;
        Ok(())
    }

    /// Drafts of this terminal. TakePOS-web drafts ("(PROV-POS<n>-<place>)") are excluded because
    /// this client replaces drafts, which would break their ref-to-place link.
    pub fn list_drafts(&self, limit: u32, terminal: &str) -> Result<Vec<Value>> {
        let t = sanitize(terminal);
        let filter = format!("(t.module_source:=:'takepos') and (t.pos_source:=:'{t}') and (t.ref:notlike:'%PROV-POS%')");
        let q = [
            ("sqlfilters", filter),
            ("status", "draft".to_string()),
            ("sortfield", "t.rowid".to_string()),
            ("sortorder", "DESC".to_string()),
            ("limit", limit.to_string()),
        ];
        self.list("/invoices", &q)
    }

    /// Recent validated standard invoices of this terminal (source for credit notes).
    pub fn list_recent(&self, limit: u32, terminal: &str) -> Result<Vec<Value>> {
        let t = sanitize(terminal);
        let filter = format!("(t.module_source:=:'takepos') and (t.pos_source:=:'{t}') and (t.type:=:0)");
        let q = [
            ("sqlfilters", filter),
            ("status", "nodrafts".to_string()),
            ("sortfield", "t.rowid".to_string()),
            ("sortorder", "DESC".to_string()),
            ("limit", limit.to_string()),
        ];
        self.list("/invoices", &q)
    }

    pub fn validate_invoice(&self, id: i64, warehouse: i64) -> Result<()> {
        let body = json!({ "idwarehouse": warehouse, "notrigger": 0 });
        self.need(self.call(Method::POST, &format!("/invoices/{id}/validate"), &[], Some(&body))?, "factura")?;
        Ok(())
    }

    pub fn payment_types(&self) -> Result<Vec<(i64, String, String)>> {
        let q = [("active", "1".to_string()), ("limit", "50".to_string())];
        Ok(self
            .list("/setup/dictionary/payment_types", &q)?
            .iter()
            .map(|p| {
                let mut label = vs(p, "label");
                if label.is_empty() {
                    label = vs(p, "libelle");
                }
                (vi(p, "id"), vs(p, "code"), label)
            })
            .filter(|(id, code, _)| *id != 0 && !code.is_empty())
            .collect())
    }

    /// Payment methods the terminal can actually charge. The backend pairs every payment type
    /// with the bank/cash account that receives the money and leaves `bank_account_id` = 0 for the
    /// ones without one; those are dropped here because Dolibarr refuses them (a cash desk only
    /// takes cash, so sending a transfer to the till is an error).
    pub fn terminal_payments(&self, terminal: &str) -> Result<Vec<TerminalPayment>> {
        let v = self.call(Method::GET, &format!("/takeposext/terminals/{terminal}/bankaccounts"), &[], None)?;
        let v = v.ok_or_else(|| anyhow!("El módulo takeposext no responde las cuentas del terminal {terminal}"))?;
        let items = v.get("payments").and_then(|p| p.as_array()).cloned().unwrap_or_default();
        Ok(items
            .iter()
            .filter_map(|p| {
                let bank_id = vi(p, "bank_account_id");
                let code = vs(p, "payment_code");
                if bank_id <= 0 || code.is_empty() {
                    return None;
                }
                Some(TerminalPayment {
                    // llx_bank_account.courant: 2 = cash desk. LIQ is Dolibarr's own cash code and
                    // covers installs that leave the account type at its default.
                    cash: vi(p, "bank_account_type") == 2 || code.eq_ignore_ascii_case("LIQ"),
                    label: vs(p, "payment_label"),
                    bank_label: vs(p, "bank_account_label"),
                    code,
                    bank_id,
                })
            })
            .collect())
    }

    /// POST /invoices/{id}/payments pays the whole REMAINING amount (negative for credit notes).
    pub fn add_payment(&self, invoice_id: i64, payment_id: i64, account_id: i64, num_payment: &str) -> Result<()> {
        let body = json!({
            "datepaye": now_ts().to_string(),
            "paymentid": payment_id,
            "closepaidinvoices": "yes",
            "accountid": account_id,
            "num_payment": num_payment,
            "comment": "takepos-tui"
        });
        self.need(self.call(Method::POST, &format!("/invoices/{invoice_id}/payments"), &[], Some(&body))?, "factura")?;
        Ok(())
    }

    /// Partial or full payment of an invoice with a given amount (POST /invoices/paymentsdistributed).
    /// Payments stack: each call adds one payment; the invoice closes when the remainder reaches 0.
    pub fn add_payment_amount(&self, invoice_id: i64, payment_id: i64, account_id: i64, num_payment: &str, amount: f64) -> Result<()> {
        let body = json!({
            "arrayofamounts": { invoice_id.to_string(): { "amount": format!("{amount:.6}"), "multicurrency_amount": "" } },
            "datepaye": now_ts().to_string(),
            "paymentid": payment_id,
            "closepaidinvoices": "yes",
            "accountid": account_id,
            "num_payment": num_payment,
            "comment": "takepos-tui"
        });
        self.need(self.call(Method::POST, "/invoices/paymentsdistributed", &[], Some(&body))?, "pagos")?;
        Ok(())
    }

    /// Search POS invoices in any state and of any terminal. All filters are optional.
    /// `from` / `to` are `YYYYMMDD` (compared with `datef`). Newest first.
    pub fn search_invoices(&self, ref_like: &str, customer_ids: &[i64], from: Option<&str>, to: Option<&str>, limit: u32) -> Result<Vec<Value>> {
        let mut parts = vec!["(t.module_source:=:'takepos')".to_string()];
        let r = sanitize(ref_like);
        if !r.is_empty() {
            parts.push(format!("(t.ref:like:'%{r}%')"));
        }
        if !customer_ids.is_empty() {
            let ids: Vec<String> = customer_ids.iter().map(|i| i.to_string()).collect();
            parts.push(format!("(t.fk_soc:in:{})", ids.join(",")));
        }
        if let Some(f) = from {
            parts.push(format!("(t.datef:>=:'{f}')"));
        }
        if let Some(t) = to {
            parts.push(format!("(t.datef:<=:'{t}')"));
        }
        let q = [
            ("sqlfilters", parts.join(" and ")),
            ("sortfield", "t.rowid".to_string()),
            ("sortorder", "DESC".to_string()),
            ("limit", limit.to_string()),
        ];
        self.list("/invoices", &q)
    }

    /// Payments registered on an invoice (shape of each item: see FIELDS.md, parsed defensively).
    pub fn invoice_payments(&self, id: i64) -> Result<Vec<Value>> {
        self.list(&format!("/invoices/{id}/payments"), &[])
    }

    /// Validated, not fully paid invoices of this terminal (candidates to receive a payment).
    pub fn list_pending(&self, limit: u32, terminal: &str) -> Result<Vec<Value>> {
        let t = sanitize(terminal);
        let filter = format!("(t.module_source:=:'takepos') and (t.pos_source:=:'{t}') and (t.paye:=:0) and (t.type:=:0)");
        let q = [
            ("sqlfilters", filter),
            ("status", "unpaid".to_string()),
            ("sortfield", "t.rowid".to_string()),
            ("sortorder", "DESC".to_string()),
            ("limit", limit.to_string()),
        ];
        self.list("/invoices", &q)
    }

    pub fn set_to_paid(&self, id: i64) -> Result<()> {
        self.need(self.call(Method::POST, &format!("/invoices/{id}/settopaid"), &[], Some(&json!({})))?, "factura")?;
        Ok(())
    }

    /// Advance applied as an extra (negative) line of a DRAFT invoice. Consumes the credit.
    pub fn use_discount(&self, invoice_id: i64, discount_id: i64) -> Result<()> {
        self.need(self.call(Method::POST, &format!("/invoices/{invoice_id}/usediscount/{discount_id}"), &[], Some(&json!({})))?, "anticipo")?;
        Ok(())
    }

    /// Advance applied as a payment of a VALIDATED invoice. Consumes the credit.
    pub fn use_credit_note(&self, invoice_id: i64, discount_id: i64) -> Result<()> {
        self.need(self.call(Method::POST, &format!("/invoices/{invoice_id}/usecreditnote/{discount_id}"), &[], Some(&json!({})))?, "anticipo")?;
        Ok(())
    }

    /// Turns a paid deposit invoice / validated credit note into an available credit.
    pub fn mark_credit_available(&self, id: i64) -> Result<()> {
        self.need(self.call(Method::POST, &format!("/invoices/{id}/markAsCreditAvailable"), &[], Some(&json!({})))?, "factura")?;
        Ok(())
    }

    // ----- payment terms and partial credits (F12) -----

    /// Payment terms dictionary: `(id, code, label, days)`. id 0 means "no terms" and is added by the caller.
    pub fn payment_terms(&self) -> Result<Vec<(i64, String, String, i64)>> {
        let q = [("active", "1".to_string()), ("limit", "50".to_string())];
        Ok(self
            .list("/setup/dictionary/payment_terms", &q)?
            .iter()
            .map(|t| {
                let mut label = vs(t, "label");
                if label.is_empty() {
                    label = vs(t, "libelle");
                }
                (vi(t, "id"), vs(t, "code"), label, vi(t, "nbjour"))
            })
            .filter(|(id, _, _, _)| *id > 0)
            .collect())
    }

    /// Sets the payment term (`llx_c_payment_term`) of an invoice; 0 = no terms. Backend module.
    pub fn set_payment_terms(&self, invoice_id: i64, term_id: i64) -> Result<()> {
        let body = json!({ "cond_reglement_id": term_id });
        self.need(self.call(Method::PUT, &format!("/takeposext/invoices/{invoice_id}/paymentterms"), &[], Some(&body))?, "condición de pago")?;
        Ok(())
    }

    /// Splits a fixed-amount discount so it can be applied in parts. The part to apply comes back as
    /// `id` / `amount_ttc`; the rest stays available as `remaining_id` / `remaining_amount_ttc`.
    /// Real response (4.000 out of 100.000):
    /// `{"id":11,"amount_ttc":4000,"remaining_id":12,"remaining_amount_ttc":80000,"original_id":10,...}`
    pub fn split_discount(&self, discount_id: i64, amount: f64) -> Result<SplitDiscount> {
        let body = json!({ "amount": format!("{amount:.6}") });
        let v = self.need(self.call(Method::POST, &format!("/takeposext/discounts/{discount_id}/split"), &[], Some(&body))?, "división del descuento")?;
        let id = if v.is_object() { vi(&v, "id") } else { value_as_id(&v)? };
        if id <= 0 {
            return Err(anyhow!("división del descuento: respuesta sin id: {v}"));
        }
        // `remaining_id` / `remaining_amount_ttc` say what is left; the caller keeps that as available credit.
        Ok(SplitDiscount { id, amount_ttc: vf(&v, "amount_ttc") })
    }

    // ----- takeposext backend module (Ok(None) = module not installed) -----

    pub fn terminals(&self) -> Result<Option<Value>> {
        self.get("/takeposext/terminals", &[])
    }

    pub fn print_invoice(&self, id: i64, terminal: &str) -> Result<Option<Value>> {
        self.call(Method::POST, &format!("/takeposext/invoices/{id}/print"), &[], Some(&json!({ "terminal": terminal })))
    }

    /// Hands the ESC/POS ticket to the TakePOS connector: the backend now says where in
    /// `print_server` (full URL of `/printer/index.php`), the same endpoint TakePOS posts to from
    /// the browser after `/print` answers with `print_return`. The connector listens with a
    /// self-signed certificate, so TLS verification is off for this LAN call only.
    pub fn print_to_connector(endpoint: &str, escpos_b64: &str) -> Result<()> {
        let endpoint = endpoint.trim();
        if endpoint.is_empty() {
            return Err(anyhow!("la respuesta no trae print_server"));
        }
        let url = if endpoint.contains(".php") { endpoint.to_string() } else { format!("{}/printer/index.php", endpoint.trim_end_matches('/')) };
        let http = Client::builder().timeout(Duration::from_secs(15)).danger_accept_invalid_certs(true).build()?;
        let resp = http.post(&url).form(&[("invoice", escpos_b64)]).send().context("No se pudo conectar con el servidor de impresión")?;
        if !resp.status().is_success() {
            return Err(anyhow!("el servidor de impresión respondió HTTP {}", resp.status().as_u16()));
        }
        Ok(())
    }

    /// Message for the UI after `print_invoice`. With method `takeposconnector` the backend builds
    /// the ESC/POS ticket but does not print it: the bytes come back in `print_return` and have to be
    /// posted to the connector it names in `print_server` (full URL of `/printer/index.php`),
    /// otherwise `printed` only means "ticket built".
    pub fn print_message(v: &Value) -> String {
        let printer = vs(v, "printer_name");
        let escpos = vs(v, "print_return");
        if !escpos.is_empty() {
            return match Self::print_to_connector(&vs(v, "print_server"), &escpos) {
                Ok(()) => format!("Impreso en {printer}"),
                Err(e) => format!("Ticket generado, no se pudo enviar al conector: {e:#}"),
            };
        }
        if v.get("printed").and_then(|x| x.as_bool()).unwrap_or(false) {
            return format!("Impreso en {printer}");
        }
        let reason = vs(v, "message");
        format!("Documento generado, no se envió a impresora ({}). G: guardar archivo", if reason.is_empty() { "sin impresora configurada".to_string() } else { reason })
    }

    pub fn line_discount(&self, invoice_id: i64, line_id: i64, amount: f64, step: f64) -> Result<Option<Value>> {
        let body = json!({ "amount": amount, "step": step });
        self.call(Method::PUT, &format!("/takeposext/invoices/{invoice_id}/lines/{line_id}/discount"), &[], Some(&body))
    }

    pub fn cash_status(&self, terminal: &str, date: &str) -> Result<Option<Value>> {
        self.get("/takeposext/cashcontrol", &[("terminal", terminal.to_string()), ("date", date.to_string())])
    }

    pub fn cash_open(&self, terminal: &str, date: &str, opening: f64) -> Result<Option<Value>> {
        let body = json!({ "terminal": terminal, "date": date, "opening": opening });
        self.call(Method::POST, "/takeposext/cashcontrol", &[], Some(&body))
    }

    pub fn cash_close(&self, id: i64, cash: f64, cheque: f64, card: f64) -> Result<Option<Value>> {
        let body = json!({ "cash": cash, "cheque": cheque, "card": card });
        self.call(Method::POST, &format!("/takeposext/cashcontrol/{id}/close"), &[], Some(&body))
    }

    pub fn cash_report(&self, path: &str, from: i64, to: i64, terminal: &str, user: Option<i64>) -> Result<Option<Value>> {
        let mut q = vec![("from", from.to_string()), ("to", to.to_string()), ("terminal", terminal.to_string())];
        if let Some(u) = user {
            q.push(("userid", u.to_string()));
        }
        self.get(path, &q)
    }
}
