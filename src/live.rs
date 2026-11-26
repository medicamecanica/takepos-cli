//! Read-only checks against a live Dolibarr + `takeposext` backend: every endpoint the app reads.
//!
//! The only non-GET call is `POST /login` (to obtain the DOLAPIKEY). No sale, payment, discount or
//! cash operation is touched, so this is safe to run on a production instance.
//!
//! Credentials come from the environment only, never from the repo: either `TAKEPOS_KEY` (an
//! existing DOLAPIKEY, no login call) or `TAKEPOS_USER` + `TAKEPOS_PASS`:
//!
//! ```text
//! TAKEPOS_URL=http://localhost/napo/api/index.php \
//! TAKEPOS_USER=dhs TAKEPOS_PASS=... TAKEPOS_ENTITY=1 TAKEPOS_TERMINAL=1 \
//!   cargo test live_read -- --nocapture
//! ```
//!
//! `live_print_ticket` needs `TAKEPOS_PRINT_ID` (invoice)
//! and sends one real ticket to the connector the backend names in `print_server`.
//!
//! Without credentials both tests skip themselves, so `cargo test` stays offline.

use crate::api::{vs, Api};
use crate::config::Config;
use anyhow::Result;
use reqwest::Method;
use secrecy::SecretString;
use serde_json::Value;

type Row = (String, Result<String, String>);

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| default.to_string())
}

fn cfg_from_env() -> Config {
    Config {
        base_url: env_or("TAKEPOS_URL", "http://localhost/napo/api/index.php"),
        entity: env_or("TAKEPOS_ENTITY", "1").parse().unwrap_or(1),
        terminal: env_or("TAKEPOS_TERMINAL", "1"),
        decimals: 0,
        ..Config::default()
    }
}

/// Session from `TAKEPOS_KEY` (no login) or from user + password. Ok(None) = no credentials.
fn session(cfg: &Config) -> Result<Option<(Api, Option<String>)>> {
    if let Ok(key) = std::env::var("TAKEPOS_KEY") {
        if !key.trim().is_empty() {
            return Ok(Some((Api::new(cfg, SecretString::from(key))?, None)));
        }
    }
    let pass = std::env::var("TAKEPOS_PASS").unwrap_or_default();
    if pass.is_empty() {
        return Ok(None);
    }
    let user = env_or("TAKEPOS_USER", "dhs");
    let key = Api::request_token(cfg, &user, &pass)?;
    Ok(Some((Api::new(cfg, key)?, Some(user))))
}

/// Records one endpoint check and echoes it, so a single failure never hides the rest.
fn report(rows: &mut Vec<Row>, name: impl Into<String>, res: Result<String>) {
    let name = name.into();
    let res = res.map_err(|e| format!("{e:#}"));
    match &res {
        Ok(detail) => {
            println!("OK    {name}");
            if !detail.is_empty() {
                println!("      {detail}");
            }
        }
        Err(e) => {
            println!("FAIL  {name}");
            println!("      {e}");
        }
    }
    rows.push((name, res));
}

fn ids(v: &Option<Value>) -> Vec<i64> {
    match v {
        Some(Value::Array(a)) => a.iter().filter_map(|o| o.get("id").and_then(|i| i.as_i64().or_else(|| i.as_str()?.parse().ok()))).collect(),
        _ => vec![],
    }
}

fn first_str(v: &Option<Value>, key: &str) -> String {
    match v {
        Some(Value::Array(a)) => a.first().map(|o| vs(o, key)).unwrap_or_default(),
        _ => String::new(),
    }
}

fn summary(v: &Option<Value>, what: &str) -> Result<String> {
    match v {
        Some(Value::Array(a)) => Ok(format!("{} {what}", a.len())),
        Some(Value::Null) => Ok(format!("0 {what}")),
        Some(_) => Ok(format!("respuesta no-lista para {what}")),
        None => Ok(format!("0 {what} (404)")),
    }
}

#[test]
fn live_print_ticket() {
    // Prints one ticket end to end: /print builds the ESC/POS and this app posts it to the connector.
    let Ok(id) = std::env::var("TAKEPOS_PRINT_ID") else {
        eprintln!("live_print: omitido (define TAKEPOS_PRINT_ID)");
        return;
    };
    let cfg = cfg_from_env();
    let Some((api, _)) = session(&cfg).expect("sesión") else {
        eprintln!("live_print: omitido (define TAKEPOS_KEY o TAKEPOS_PASS)");
        return;
    };
    let id: i64 = id.parse().expect("TAKEPOS_PRINT_ID numérico");
    let v = api.print_invoice(id, &cfg.terminal).expect("print").expect("módulo backend");
    println!("method={} printer={} print_return={} bytes", vs(&v, "method"), vs(&v, "printer_name"), vs(&v, "print_return").len());
    println!("print_server={}", vs(&v, "print_server"));
    let msg = Api::print_message(&v);
    println!("mensaje: {msg}");
    assert!(msg.starts_with("Impreso"), "el ticket no llegó al conector: {msg}");
}

#[test]
fn live_read_all_endpoints() {
    let cfg = cfg_from_env();
    let Some((api, user)) = session(&cfg).expect("sesión") else {
        eprintln!("live_read: omitido (define TAKEPOS_KEY o TAKEPOS_PASS; ver la cabecera de src/live.rs)");
        return;
    };
    let terminal = cfg.terminal.clone();
    let mut rows: Vec<Row> = Vec::new();

    println!("\nservidor {} · entidad {} · terminal {} · usuario {}\n", cfg.base_url, cfg.entity, terminal, user.as_deref().unwrap_or("(token)"));

    // El único POST de la suite: pide el DOLAPIKEY (si no vino ya en TAKEPOS_KEY).
    match &user {
        Some(u) => report(&mut rows, "POST /login", Ok(format!("token obtenido para {u}"))),
        None => report(&mut rows, "sesión", Ok("DOLAPIKEY de TAKEPOS_KEY (sin /login)".to_string())),
    }
    let api = api;
    api.set_price_level(1);

    // ----- sesión -----
    report(&mut rows, "GET /status", api.status().map(|v| format!("Dolibarr {v}")));
    report(&mut rows, "GET /users/info", api.user_info().map(|u| format!("id {} · {} · admin={}", u.id, u.name, u.admin)));

    // ----- productos -----
    let pcall = api.call(Method::GET, "/products", &[("limit", "10".to_string()), ("sortfield", "t.rowid".to_string()), ("sortorder", "DESC".to_string())], None);
    report(&mut rows, "GET /products", pcall.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).and_then(|v| summary(v, "productos")));
    let products = pcall.ok().flatten();

    if let Some(id) = ids(&products).first() {
        report(&mut rows, format!("GET /products/{{id}} ({id})"), api.product_by_id(*id, true).map(|p| match p {
            Some(p) => format!("{} · {} · precio {:.2} · stock {:?}", p.reference, p.label, p.price_ht, p.stock),
            None => "no encontrado".to_string(),
        }));
    }
    let pref = first_str(&products, "ref");
    if !pref.is_empty() {
        report(&mut rows, format!("GET /products/ref/{{ref}} ({pref})"), api.product_by_ref(&pref).map(|p| p.map(|p| format!("#{} {}", p.id, p.label)).unwrap_or_else(|| "no encontrado".into())));
    }
    let pbarcode = first_str(&products, "barcode");
    if !pbarcode.is_empty() {
        report(&mut rows, format!("GET /products/barcode/{{barcode}} ({pbarcode})"), api.product_by_barcode(&pbarcode).map(|p| p.map(|p| format!("#{} {}", p.id, p.label)).unwrap_or_else(|| "no encontrado".into())));
    }
    report(&mut rows, "GET /products?sqlfilters (búsqueda)", api.search_products("a").map(|v| format!("{} productos", v.len())));

    // ----- terceros -----
    let scall = api.call(Method::GET, "/thirdparties", &[("limit", "10".to_string()), ("sortfield", "t.rowid".to_string()), ("sortorder", "DESC".to_string())], None);
    report(&mut rows, "GET /thirdparties", scall.as_ref().map_err(|e| anyhow::anyhow!("{e:#}")).and_then(|v| summary(v, "terceros")));
    let socs = scall.ok().flatten();

    if let Some(id) = ids(&socs).first() {
        report(&mut rows, format!("GET /thirdparties/{{id}} ({id})"), api.thirdparty(*id).map(|c| match c {
            Some(c) => format!("{} · crédito {:.2} · nivel {}", c.name, c.credit, c.price_level),
            None => "no encontrado".to_string(),
        }));
        report(&mut rows, format!("GET /thirdparties/{{id}}/fixedamountdiscounts ({id})"), api.credits(*id).map(|v| format!("{} créditos", v.len())));
    }
    let scode = first_str(&socs, "code_client");
    if !scode.is_empty() {
        report(&mut rows, format!("GET /thirdparties/barcode/{{barcode}} ({scode})"), api.thirdparty_by_barcode(&scode).map(|c| c.map(|c| format!("#{} {}", c.id, c.name)).unwrap_or_else(|| "no encontrado".into())));
    }
    report(&mut rows, "GET /thirdparties?sqlfilters (búsqueda)", api.search_customers("a").map(|v| format!("{} terceros", v.len())));

    // ----- facturas -----
    report(&mut rows, "GET /invoices?sqlfilters (borradores)", api.list_drafts(10, &terminal).map(|v| format!("{} borradores", v.len())));
    report(&mut rows, "GET /invoices?sqlfilters (recientes)", api.list_recent(10, &terminal).map(|v| format!("{} validadas", v.len())));
    report(&mut rows, "GET /invoices?sqlfilters (pendientes)", api.list_pending(10, &terminal).map(|v| format!("{} pendientes", v.len())));

    let invoices = api.search_invoices("", &[], None, None, 10).unwrap_or_default();
    report(&mut rows, "GET /invoices?sqlfilters (búsqueda)", Ok(format!("{} facturas", invoices.len())));

    if let Some(inv) = invoices.first() {
        let id = inv.get("id").and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok())).unwrap_or(0);
        let reference = vs(inv, "ref");
        if id > 0 {
            report(&mut rows, format!("GET /invoices/{{id}} ({id})"), api.get_invoice(id).map(|v| format!("{} · total {} · pagado {}", vs(&v, "ref"), vs(&v, "total_ttc"), vs(&v, "paye"))));
            report(&mut rows, format!("GET /invoices/{{id}}/payments ({id})"), api.invoice_payments(id).map(|v| format!("{} pagos", v.len())));
        }
        if !reference.is_empty() {
            report(&mut rows, format!("GET /invoices/ref/{{ref}} ({reference})"), api.invoice_by_ref(&reference).map(|v| v.map(|v| vs(&v, "ref")).unwrap_or_else(|| "no encontrada".into())));
        }
    }

    // ----- diccionarios y bancos -----
    report(&mut rows, "GET /setup/dictionary/payment_types", api.payment_types().map(|v| format!("{} formas de pago", v.len())));
    report(&mut rows, "GET /setup/dictionary/payment_terms", api.payment_terms().map(|v| format!("{} condiciones de pago", v.len())));
    report(&mut rows, format!("GET /takeposext/terminals/{terminal}/bankaccounts"), api.terminal_payments(&terminal).map(|v| {
        format!("{} métodos con cuenta: {}", v.len(), v.iter().map(|p| format!("{}/{}", p.label, p.bank_label)).collect::<Vec<_>>().join(", "))
    }));

    // ----- backend takeposext -----
    report(&mut rows, "GET /takeposext/terminals", match api.terminals() {
        Ok(Some(v)) => Ok(format!("{} terminales", v.pointer("/terminals").and_then(|t| t.as_array()).map(|a| a.len()).unwrap_or(0))),
        Ok(None) => Ok("módulo backend ausente (404)".into()),
        Err(e) => Err(e),
    });

    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
    report(&mut rows, "GET /takeposext/cashcontrol", match api.cash_status(&terminal, &today) {
        Ok(Some(v)) => Ok(format!("caja de {today}: {}", if v.get("exists").and_then(|b| b.as_bool()).unwrap_or(false) { "abierta" } else { "sin abrir" })),
        Ok(None) => Ok("módulo backend ausente (404)".into()),
        Err(e) => Err(e),
    });

    let (from, to) = (crate::api::day_start_ts(), crate::api::now_ts());
    for path in ["/takeposext/cashreport", "/takeposext/cashhourly"] {
        report(&mut rows, format!("GET {path}"), match api.cash_report(path, from, to, &terminal, None) {
            Ok(Some(v)) => Ok(format!("respuesta con {} campos", v.as_object().map(|o| o.len()).unwrap_or(0))),
            Ok(None) => Ok("módulo backend ausente (404)".into()),
            Err(e) => Err(e),
        });
    }

    // ----- resumen -----
    let failed: Vec<&Row> = rows.iter().filter(|(_, r)| r.is_err()).collect();
    println!("\n{} comprobaciones · {} OK · {} con error", rows.len(), rows.len() - failed.len(), failed.len());
    if !failed.is_empty() {
        for (name, res) in &failed {
            println!("  - {name}: {}", res.as_ref().err().cloned().unwrap_or_default());
        }
        println!();
        panic!("{} endpoint(s) de lectura fallaron", failed.len());
    }
    println!();
}
