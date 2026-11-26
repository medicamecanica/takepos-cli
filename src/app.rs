//! Application state and keyboard handling. Everything the cashier does goes through `on_key`.

use crate::api::*;
use crate::config::{AdvanceMode, Config};
use crate::flows::{HourlyState, ReportState};
use anyhow::{anyhow, Result};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use secrecy::{ExposeSecret, SecretString};
use zeroize::Zeroize;
use serde_json::Value;
use std::rc::Rc;

pub const MENU: [&str; 13] = [
    "Consultas de producto / stock   (Alt+F2)",
    "Pre-liquidación                 (Alt+F3)",
    "Ventas congeladas (lista)",
    "Buscar factura                  (F7)",
    "Facturas pendientes de pago     (Alt+F5)",
    "Ventas por hora                 (F8)",
    "Cierre de caja / reporte        (F9)",
    "Anticipos                       (Alt+F6)",
    "Nota crédito                    (F3)",
    "Configuración (solo admin)",
    "Cambiar de usuario              (F2)",
    "Anular venta                    (Alt+F12)",
    "Salir                           (Ctrl+Q)",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Lookup,
    Lines,
}

#[derive(Clone)]
pub struct PayMethod {
    /// Dolibarr payment type id (`paymentid` of the payment calls).
    pub id: i64,
    /// `payment_label/bank_account_label`, as the terminal pairs them.
    pub label: String,
    /// Bank/cash account that receives the money for this method (never a default one).
    pub bank_id: i64,
    pub bank_label: String,
    /// Cash desk: it may take more than the balance and give change.
    pub cash: bool,
}

/// Terminal settings served by the `takeposext` backend (mirrors TakePOS constants).
#[derive(Clone)]
pub struct TerminalConf {
    pub name: String,
    pub thirdparty: Option<i64>,
    pub warehouse: Option<i64>,
    pub no_decrease_stock: bool,
    pub qty_in_stock: bool,
    pub forbid_default_customer: bool,
    pub group_same: bool,
}

impl Default for TerminalConf {
    fn default() -> Self {
        TerminalConf {
            name: String::new(),
            thirdparty: None,
            warehouse: None,
            no_decrease_stock: false,
            qty_in_stock: false,
            forbid_default_customer: false,
            group_same: true,
        }
    }
}

impl TerminalConf {
    pub fn from_json(t: &Value) -> TerminalConf {
        let opt = |k: &str| {
            let n = vi(t, k);
            if n > 0 {
                Some(n)
            } else {
                None
            }
        };
        let opts = t.get("options");
        let flag = |k: &str, def: bool| -> bool {
            match opts.and_then(|o| o.get(k)) {
                Some(Value::Bool(b)) => *b,
                Some(Value::String(s)) => s != "0" && !s.is_empty(),
                Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
                _ => def,
            }
        };
        TerminalConf {
            name: vs(t, "name"),
            thirdparty: opt("thirdparty_id"),
            warehouse: opt("warehouse_id"),
            no_decrease_stock: t.get("no_decrease_stock").and_then(|x| x.as_bool()).unwrap_or(false),
            qty_in_stock: flag("qty_in_stock", false),
            forbid_default_customer: flag("forbid_sales_to_default_customer", false),
            group_same: flag("group_same_product", true),
        }
    }
}

#[derive(Debug)]
pub enum PayStage {
    /// Pick the payment method.
    Choose,
    /// Type the amount received (empty = the whole balance, after a confirmation).
    Amount,
    /// Confirm paying the whole balance.
    ConfirmFull,
    /// Leave a validated invoice with a pending balance.
    ConfirmLeave,
    /// Pick a payment term to validate without collecting anything (deferred payment).
    NoPayTerms,
    /// Confirm validating without payment with the chosen term.
    NoPayConfirm,
    /// Pick one of the thirdparty's fixed-amount credits to apply to this invoice.
    DiscountPick,
    /// Type how much of that credit to apply (it can go down, never up).
    DiscountAmount,
}

/// A payment term of the dictionary (diferido).
#[derive(Clone, Debug)]
pub struct PayTerm {
    pub id: i64,
    pub label: String,
    pub days: i64,
}

impl PayTerm {
    pub fn text(&self) -> String {
        if self.id == 0 {
            "Sin condición (0)".to_string()
        } else if self.days > 0 {
            format!("{} — {} días", self.label, self.days)
        } else {
            self.label.clone()
        }
    }
}

pub struct Payment {
    pub invoice_id: i64,
    /// Invoice total_ttc as computed by the server.
    pub total: f64,
    /// Credits that will be applied as payment (advance_mode = payment), before validation only.
    pub credits: f64,
    /// Server `remaintopay`; authoritative once the invoice is validated.
    pub remain: f64,
    pub methods: Vec<PayMethod>,
    pub sel: usize,
    pub stage: PayStage,
    pub tender: String,
    pub reference: String,
    /// Once validated the invoice can no longer be edited or deleted.
    pub validated: bool,
    /// true = paying the sale in progress; false = paying a pending invoice picked from the list.
    pub from_sale: bool,
    /// Payments registered on this screen (method label, amount the server really took).
    pub made: Vec<(String, f64)>,
    pub note: Option<String>,
    pub error: Option<String>,
    /// Customer of the invoice: needed for its credits and for the available-credit line.
    pub socid: i64,
    pub customer: String,
    /// Credit the thirdparty has available (`absolute_creditnote`).
    pub credit: f64,
    /// Payment terms, loaded the first time V is pressed.
    pub terms: Vec<PayTerm>,
    pub term_sel: usize,
    /// Fixed-amount credits of the thirdparty, loaded the first time D is pressed.
    pub discounts: Vec<Credit>,
    pub disc_sel: usize,
    pub disc_amount: String,
    /// Credit whose amount is being typed (the one picked in `DiscountPick`).
    pub disc_pick: Option<Credit>,
    /// true = giving money back on a credit note: the amount typed is a magnitude and the
    /// server books it negative (it negates `type = 2` invoices itself).
    pub refund: bool,
    /// Payment terms of the invoice being paid (`cond_reglement_doc`).
    pub condition: String,
    /// `cond_reglement_id` the invoice already has; 0 = none. A draft with one skips the term list.
    pub term_id: i64,
    /// `date_lim_reglement` of the invoice; 0 = none.
    pub due_ts: i64,
    /// Dolibarr invoice type: 0 standard, 2 credit note, 3 deposit (an advance).
    pub kind: i64,
}

impl Payment {
    /// Balance still to collect, as a magnitude (to refund, when `refund`).
    pub fn due(&self) -> f64 {
        if self.refund {
            rd(self.remain.abs())
        } else if self.validated {
            rd(self.remain.max(0.0))
        } else {
            rd((self.total - self.credits).max(0.0))
        }
    }

    /// Already paid (or refunded), only meaningful once validated.
    pub fn paid(&self) -> f64 {
        if self.refund {
            rd((self.total - self.remain).abs())
        } else if self.validated {
            rd((self.total - self.remain).max(0.0))
        } else {
            0.0
        }
    }
}

pub struct Done {
    pub invoice_id: i64,
    pub reference: String,
    pub total: f64,
    pub tendered: Option<f64>,
    pub change: f64,
    pub method: String,
    /// true = the money went out (refund of a credit note).
    pub refund: bool,
    /// Dolibarr invoice type of what was closed: 0 standard, 2 credit note, 3 deposit (advance).
    pub kind: i64,
    /// Balance left to collect: set when the invoice is validated without payment (deferred).
    pub pending: Option<f64>,
    /// What was collected when the receipt is not a plain sale payment (an advance's installment).
    pub note: Option<String>,
    pub print_msg: Option<String>,
    /// (filename, base64) returned by the print endpoint.
    pub doc: Option<(String, String)>,
}

pub struct LoginForm {
    pub user: String,
    pub pass: String,
    /// 0 = user field, 1 = password field
    pub idx: usize,
    pub msg: Option<(String, bool)>,
}

impl LoginForm {
    pub fn new() -> LoginForm {
        LoginForm { user: String::new(), pass: String::new(), idx: 0, msg: None }
    }
}

pub struct SettingsForm {
    /// 0 base_url, 1 entity, 2 terminal, 3 decimals, 4 discount_step, 5 advance_mode,
    /// 6 auto_print, 7 default customer, 8 bank account, 9 warehouse
    pub fields: Vec<String>,
    pub idx: usize,
    pub msg: Option<(String, bool)>,
    pub first_run: bool,
}

pub struct Draft {
    pub id: i64,
    pub reference: String,
    pub customer_id: i64,
    pub total: f64,
    /// `date_lim_reglement` of the invoice; 0 = none. Used for the urgency badge of the lists.
    pub due_ts: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DraftKind {
    Frozen,
    CreditSource,
    Pending,
    Search,
}

pub enum ConfirmKind {
    DeleteLine,
    CancelSale,
    Quit,
    Logout,
    OpenCash,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FormKind {
    Line,
    CashOpen,
    CashClose,
    NewAdvance,
    CreditSource,
    ReportRange,
    InvoiceSearch,
}

pub struct Form {
    pub kind: FormKind,
    pub title: String,
    pub labels: Vec<String>,
    pub values: Vec<String>,
    pub numeric: Vec<bool>,
    pub idx: usize,
    pub hint: String,
    /// Extra id the submit handler needs (e.g. cash control id).
    pub aux: i64,
}

impl Form {
    /// fields: (label, initial value, numeric only)
    pub fn new(kind: FormKind, title: &str, hint: &str, fields: &[(&str, String, bool)]) -> Form {
        Form {
            kind,
            title: title.to_string(),
            labels: fields.iter().map(|f| f.0.to_string()).collect(),
            values: fields.iter().map(|f| f.1.clone()).collect(),
            numeric: fields.iter().map(|f| f.2).collect(),
            idx: 0,
            hint: hint.to_string(),
            aux: 0,
        }
    }
}

#[allow(dead_code)]
pub struct CnLine {
    pub line_id: i64,
    pub fk_product: i64,
    pub label: String,
    pub desc: String,
    pub qty_max: f64,
    pub qty: f64,
    pub selected: bool,
    pub subprice: f64,
    pub vat: f64,
    pub remise: f64,
    pub kind: i64,
}

/// What to do with the value of a credit note, in the same cycle as a normal invoice:
/// refund it whole, refund it in parts through the payment screen, or leave it (Esc).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum NcDest {
    /// Refund the whole note right away (the default).
    Total,
    /// Validate the note and refund it in parts, like any invoice with a balance.
    Partial,
}

pub struct CreditNoteDlg {
    pub invoice_id: i64,
    pub reference: String,
    pub socid: i64,
    pub lines: Vec<CnLine>,
    pub sel: usize,
    /// Where the value goes; Esc leaves the dialog without creating the note.
    pub dest: NcDest,
}

impl CreditNoteDlg {
    pub fn total(&self) -> f64 {
        rd(self.lines.iter().filter(|l| l.selected).map(|l| l.qty * l.subprice * (1.0 - l.remise / 100.0) * (1.0 + l.vat / 100.0)).sum())
    }
}

/// Read-only view of one invoice with the actions that make sense for its state.
pub struct InvoiceView {
    pub id: i64,
    pub reference: String,
    /// Dolibarr invoice type: 0 standard, 2 credit note, 3 deposit.
    pub kind: i64,
    /// 0 draft, 1 validated, 2 paid (legacy), 3 abandoned.
    pub status: i64,
    pub paye: bool,
    pub customer: String,
    pub date: String,
    pub total: f64,
    pub paid: f64,
    pub remain: f64,
    /// Payment terms (`cond_reglement_doc`) as the server labels them.
    pub terms: String,
    /// `date_lim_reglement`; 0 = no due date.
    pub due_ts: i64,
    /// (label, qty, total ttc)
    pub lines: Vec<(String, f64, f64)>,
    /// (method, amount, date)
    pub payments: Vec<(String, f64, String)>,
    pub scroll: usize,
    /// true = opened from the payment screen: only review and print, the actions are disabled.
    pub readonly: bool,
}

pub enum Modal {
    None,
    Help,
    Menu(usize),
    Results { items: Vec<Product>, sel: usize },
    Form(Form),
    Confirm(ConfirmKind),
    Customer { query: String, items: Vec<Customer>, sel: usize, dirty: bool, new_name: Option<String> },
    Drafts { items: Vec<Draft>, sel: usize, kind: DraftKind },
    Consult { input: String, result: Vec<String> },
    Preview,
    AdvanceMenu(usize),
    /// Payment terms of a new advance, before creating it (Enter creates, Esc returns the form).
    AdvanceTerms { form: Box<Form>, items: Vec<PayTerm>, sel: usize, total: f64, initial: f64, concept: String },
    Credits { items: Vec<Credit>, sel: usize },
    CreditNote(CreditNoteDlg),
    Invoice(InvoiceView),
}

pub enum Screen {
    Login(LoginForm),
    Sale,
    Payment(Payment),
    Done(Done),
    Settings(SettingsForm),
    Report(ReportState),
    Hourly(HourlyState),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScreenKind {
    Login,
    Sale,
    Payment,
    Done,
    Settings,
    Report,
    Hourly,
}

enum Lookup {
    Products(Vec<Product>),
    Customer(Customer),
}

pub struct App {
    pub cfg: Config,
    pub api: Option<Rc<Api>>,
    pub screen: Screen,
    pub modal: Modal,
    pub focus: Focus,
    pub lookup: String,
    pub lines: Vec<SaleLine>,
    pub line_sel: usize,
    pub customer: Option<Customer>,
    pub default_customer: Option<Customer>,
    /// Advances/credits chosen for the current sale (applied according to cfg.advance_mode).
    pub credits: Vec<Credit>,
    pub user: UserInfo,
    pub tp: TerminalConf,
    /// takeposext backend module available.
    pub backend: bool,
    pub draft_id: Option<i64>,
    pub status: Option<(String, bool)>,
    pub quit: bool,
    /// Set after blocking network calls so queued key repeats are discarded (no double submit).
    pub drain: bool,
    pub(crate) pay_cache: Option<Vec<PayMethod>>,
}

// ---------- formatting / parsing helpers ----------

pub fn money(v: f64) -> String {
    let d = decimals();
    let f = 10f64.powi(d as i32);
    let scaled = (v.abs() * f).round() as u64;
    let (int, frac) = (scaled / (f as u64), scaled % (f as u64));
    let s = int.to_string();
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push('.');
        }
        out.push(ch);
    }
    let frac_s = if d > 0 { format!(",{:0width$}", frac, width = d) } else { String::new() };
    format!("{}${}{}", if v < 0.0 && scaled > 0 { "-" } else { "" }, out, frac_s)
}

/// Money typed by the cashier (es-CO style): "12.500", "12.500,50", "12500", "12500.5".
pub fn parse_amount(s: &str) -> Option<f64> {
    let t: String = s.chars().filter(|c| !c.is_whitespace() && *c != '$').collect();
    if t.is_empty() {
        return None;
    }
    let norm = if t.contains(',') {
        t.replace('.', "").replace(',', ".")
    } else {
        let dots = t.matches('.').count();
        match t.find('.') {
            Some(pos) if dots > 1 || t.len() - pos - 1 == 3 => t.replace('.', ""),
            _ => t,
        }
    };
    norm.parse::<f64>().ok().filter(|v| v.is_finite())
}

pub fn parse_qty(s: &str) -> Option<f64> {
    s.trim().replace(',', ".").parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0 && *v <= 999_999.0)
}

fn resolve(api: &Api, q: &str) -> Result<Vec<Product>> {
    if let Some(p) = api.product_by_barcode(q)? {
        return Ok(vec![p]);
    }
    if let Some(p) = api.product_by_ref(q)? {
        return Ok(vec![p]);
    }
    api.search_products(q)
}

/// Days past the due date: > 0 overdue, 0 due today, < 0 still in time; None = no due date.
pub fn overdue_days(due_ts: i64) -> Option<i64> {
    if due_ts <= 0 {
        return None;
    }
    Some((now_ts() - due_ts).div_euclid(86_400))
}

/// Due date as `dd/mm/aaaa` (empty when the invoice has none).
pub fn due_date(due_ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local.timestamp_opt(due_ts, 0).single().map(|d| d.format("%d/%m/%Y").to_string()).unwrap_or_default()
}

/// Short urgency badge for the lists: `VENCIDA 5d`, `vence hoy`, `en 3d` or empty.
pub fn due_badge(due_ts: i64) -> String {
    match overdue_days(due_ts) {
        None => String::new(),
        Some(d) if d > 0 => format!("VENCIDA {d}d"),
        Some(0) => "vence hoy".to_string(),
        Some(d) => format!("en {}d", -d),
    }
}

/// Short stock label used in product lists.
pub fn stock_label(p: &Product) -> String {
    match p.stock {
        Some(s) => format!("📦 {}", if s.fract() == 0.0 { format!("{}", s as i64) } else { format!("{s:.2}") }),
        None => "📦 ?".to_string(),
    }
}

impl SettingsForm {
    fn from_config(cfg: &Config, first_run: bool) -> Self {
        let opt = |o: Option<i64>| o.map(|v| v.to_string()).unwrap_or_default();
        SettingsForm {
            fields: vec![
                cfg.base_url.clone(),
                cfg.entity.to_string(),
                cfg.terminal.clone(),
                cfg.decimals.to_string(),
                format!("{}", cfg.discount_step),
                if cfg.advance_mode == AdvanceMode::Line { "line".into() } else { "payment".into() },
                if cfg.auto_print { "si".into() } else { "no".into() },
                opt(cfg.default_customer_id),
                opt(cfg.default_warehouse_id),
            ],
            idx: 0,
            msg: None,
            first_run,
        }
    }

    fn to_config(&self) -> Result<Config> {
        let base = self.fields[0].trim().trim_end_matches('/').to_string();
        if !(base.starts_with("https://") || base.starts_with("http://")) {
            return Err(anyhow!("La URL base debe empezar por https:// (o http://)"));
        }
        let entity: u32 = self.fields[1].trim().parse().map_err(|_| anyhow!("Entidad inválida"))?;
        let terminal = self.fields[2].trim().to_string();
        let terminal = if terminal.is_empty() { "1".to_string() } else { terminal };
        let decimals: u8 = self.fields[3].trim().parse().map_err(|_| anyhow!("Decimales inválidos (0-6)"))?;
        if decimals > 6 {
            return Err(anyhow!("Decimales inválidos (0-6)"));
        }
        let step = if self.fields[4].trim().is_empty() { 0.0 } else { parse_amount(&self.fields[4]).ok_or_else(|| anyhow!("Paso de descuento inválido"))? };
        let opt = |s: &str| -> Result<Option<i64>> {
            let s = s.trim();
            if s.is_empty() {
                Ok(None)
            } else {
                s.parse().map(Some).map_err(|_| anyhow!("Valor numérico inválido"))
            }
        };
        Ok(Config {
            base_url: base,
            entity,
            terminal,
            decimals,
            discount_step: step.max(0.0),
            advance_mode: if self.fields[5] == "payment" { AdvanceMode::Payment } else { AdvanceMode::Line },
            auto_print: self.fields[6] == "si",
            default_customer_id: opt(&self.fields[7])?,
            default_warehouse_id: opt(&self.fields[8])?,
        })
    }
}

impl App {
    pub fn new() -> App {
        let mut app = App {
            cfg: Config::default(),
            api: None,
            screen: Screen::Login(LoginForm::new()),
            modal: Modal::None,
            focus: Focus::Lookup,
            lookup: String::new(),
            lines: vec![],
            line_sel: 0,
            customer: None,
            default_customer: None,
            credits: vec![],
            user: UserInfo::default(),
            tp: TerminalConf::default(),
            backend: false,
            draft_id: None,
            status: None,
            quit: false,
            drain: false,
            pay_cache: None,
        };
        match Config::load() {
            Ok(Some(cfg)) => {
                set_decimals(cfg.decimals);
                app.cfg = cfg;
            }
            Ok(None) => {
                let mut f = SettingsForm::from_config(&app.cfg, true);
                f.msg = Some(("Primera ejecución: configure el servidor (luego cada usuario entra con su API key).".into(), false));
                app.screen = Screen::Settings(f);
            }
            Err(e) => {
                let mut f = SettingsForm::from_config(&app.cfg, true);
                f.msg = Some((format!("{e:#}"), true));
                app.screen = Screen::Settings(f);
            }
        }
        app
    }

    // ---------- status helpers ----------

    pub(crate) fn info(&mut self, m: impl Into<String>) {
        self.status = Some((m.into(), false));
    }
    pub(crate) fn warn(&mut self, m: impl Into<String>) {
        self.status = Some((m.into(), true));
    }
    pub(crate) fn err(&mut self, e: anyhow::Error) {
        self.status = Some((format!("{e:#}"), true));
    }

    pub(crate) fn api(&mut self) -> Option<Rc<Api>> {
        if self.api.is_none() {
            self.warn("Sin sesión: ingrese de nuevo.");
        }
        self.api.clone()
    }

    // ---------- login / logout ----------

    /// user + password -> API token (POST /login), then the normal session start. The password is
    /// never stored; the token lives in memory only.
    fn login_with_password(&mut self, user: &str, pass: &str) -> Result<()> {
        let token = Api::request_token(&self.cfg, user, pass)?;
        self.start_session(token.expose_secret())
    }

    fn start_session(&mut self, key: &str) -> Result<()> {
        if key.trim().is_empty() {
            return Err(anyhow!("Sin credenciales"));
        }
        let api = Rc::new(Api::new(&self.cfg, SecretString::from(key.trim().to_string()))?);
        let user = api.user_info()?;
        set_decimals(self.cfg.decimals);

        let mut note: Option<String> = None;
        let mut tp = TerminalConf::default();
        let mut backend = false;
        match api.terminals() {
            Ok(Some(v)) => {
                backend = true;
                let terms = v.get("terminals").and_then(|t| t.as_array()).cloned().unwrap_or_default();
                match terms.iter().find(|t| vs(t, "id") == self.cfg.terminal) {
                    Some(t) => tp = TerminalConf::from_json(t),
                    None => note = Some(format!("El terminal {} no existe en TakePOS", self.cfg.terminal)),
                }
            }
            Ok(None) => note = Some("Módulo backend takeposext no instalado: sin impresión, caja ni descuento exacto".into()),
            Err(e) => note = Some(format!("takeposext: {e:#}")),
        }
        let cust_id = self.cfg.default_customer_id.or(tp.thirdparty);
        let default_customer = match cust_id {
            Some(id) => api.thirdparty(id)?,
            None => None,
        };
        self.user = user;
        self.tp = tp;
        self.backend = backend;
        self.default_customer = default_customer;
        self.api = Some(api);
        self.pay_cache = None;
        self.reset_sale();
        self.screen = Screen::Sale;
        self.modal = Modal::None;
        match note {
            Some(n) => self.warn(n),
            None => self.info(format!("Sesión: {}  ·  terminal {} {}", self.user.name, self.cfg.terminal, self.tp.name)),
        }
        if self.backend {
            self.check_cash_control();
        }
        Ok(())
    }

    pub(crate) fn logout(&mut self) {
        self.api = None;
        self.user = UserInfo::default();
        self.backend = false;
        self.reset_sale();
        self.modal = Modal::None;
        self.pay_cache = None;
        self.status = None;
        self.screen = Screen::Login(LoginForm::new());
    }

    fn key_login(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Screen::Login(f) = &mut self.screen else { return };
        match k.code {
            KeyCode::Esc => self.quit = true,
            KeyCode::Tab | KeyCode::Down | KeyCode::Up | KeyCode::BackTab => f.idx = 1 - f.idx,
            KeyCode::Backspace => {
                if f.idx == 0 {
                    f.user.pop();
                } else {
                    f.pass.pop();
                }
            }
            KeyCode::Char('u') if ctrl => {
                if f.idx == 0 {
                    f.user.clear();
                } else {
                    f.pass.zeroize();
                }
            }
            KeyCode::Char(c) if !ctrl => {
                if f.idx == 0 {
                    f.user.push(c);
                } else {
                    f.pass.push(c);
                }
            }
            KeyCode::Enter => {
                if f.idx == 0 {
                    f.idx = 1;
                    return;
                }
                let user = f.user.trim().to_string();
                let mut pass = std::mem::take(&mut f.pass);
                self.drain = true;
                let res = self.login_with_password(&user, &pass);
                pass.zeroize();
                if let Err(e) = res {
                    if let Screen::Login(f) = &mut self.screen {
                        f.msg = Some((format!("{e:#}"), true));
                        f.idx = 1;
                    }
                }
            }
            _ => {}
        }
    }

    // ---------- settings (admin only) ----------

    pub(crate) fn open_settings(&mut self) {
        if !self.user.admin {
            return self.warn("Solo un usuario administrador (admin=1) puede abrir la configuración.");
        }
        self.screen = Screen::Settings(SettingsForm::from_config(&self.cfg, false));
    }

    fn key_settings(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let Screen::Settings(f) = &mut self.screen else { return };
        match k.code {
            KeyCode::Esc => {
                let first = f.first_run;
                if first {
                    self.quit = true;
                } else {
                    self.screen = Screen::Sale;
                }
            }
            KeyCode::Tab | KeyCode::Down => f.idx = (f.idx + 1) % f.fields.len(),
            KeyCode::BackTab | KeyCode::Up => f.idx = (f.idx + f.fields.len() - 1) % f.fields.len(),
            KeyCode::Backspace => {
                if !matches!(f.idx, 5 | 6) {
                    f.fields[f.idx].pop();
                }
            }
            KeyCode::F(10) => self.save_settings(),
            KeyCode::Char('s') if ctrl => self.save_settings(),
            KeyCode::Char('t') if ctrl => self.test_settings(),
            KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') if matches!(f.idx, 5 | 6) => {
                let v = &mut f.fields[f.idx];
                *v = match v.as_str() {
                    "line" => "payment".into(),
                    "payment" => "line".into(),
                    "si" => "no".into(),
                    _ => "si".into(),
                };
            }
            KeyCode::Char(c) if !ctrl && !matches!(f.idx, 5 | 6) => {
                let numeric_only = matches!(f.idx, 1 | 3 | 7 | 8 | 9);
                let money_like = f.idx == 4;
                if (!numeric_only && !money_like) || c.is_ascii_digit() || (money_like && (c == '.' || c == ',')) {
                    f.fields[f.idx].push(c);
                }
            }
            _ => {}
        }
    }

    fn set_form_msg(&mut self, m: String, is_err: bool) {
        if let Screen::Settings(f) = &mut self.screen {
            f.msg = Some((m, is_err));
        }
    }

    /// "Probar servidor". Dolibarr answers /status only with a token, so: with a session the test
    /// uses it (also reporting whether takeposext is installed); without one, an HTTP 401/403 from
    /// the API still proves the server and the API path are reachable.
    fn test_settings(&mut self) {
        let cfg = match &self.screen {
            Screen::Settings(f) => f.to_config(),
            _ => return,
        };
        let session = self.api.clone();
        let res = cfg.and_then(|cfg| match session {
            Some(api) => {
                let a = api.rebased(&cfg)?;
                let ver = a.status()?;
                let ext = match a.terminals() {
                    Ok(Some(_)) => "takeposext instalado",
                    Ok(None) => "takeposext NO instalado",
                    Err(_) => "takeposext: sin acceso",
                };
                Ok(format!("Servidor OK: Dolibarr {ver} · {ext}"))
            }
            None => {
                let a = Api::new(&cfg, SecretString::from(String::new()))?;
                match a.status() {
                    Ok(v) => Ok(format!("Servidor responde: Dolibarr {v}")),
                    Err(e) => {
                        let m = format!("{e:#}");
                        if m.contains("HTTP 401") || m.contains("HTTP 403") {
                            Ok("Servidor alcanzable: la API responde y exige inicio de sesión (normal sin usuario)".to_string())
                        } else {
                            Err(e)
                        }
                    }
                }
            }
        });
        match res {
            Ok(m) => self.set_form_msg(m, false),
            Err(e) => self.set_form_msg(format!("{e:#}"), true),
        }
    }

    fn save_settings(&mut self) {
        let (res, first) = match &self.screen {
            Screen::Settings(f) => (f.to_config(), f.first_run),
            _ => return,
        };
        match res.and_then(|c| c.save().map(|_| c)) {
            Ok(cfg) => {
                let relogin = first || cfg.base_url != self.cfg.base_url || cfg.entity != self.cfg.entity;
                self.cfg = cfg;
                set_decimals(self.cfg.decimals);
                self.pay_cache = None;
                if relogin {
                    self.logout();
                    self.info("Configuración guardada: ingrese con su API key");
                } else {
                    self.screen = Screen::Sale;
                    self.reload_terminal();
                    self.info("Configuración guardada");
                }
            }
            Err(e) => self.set_form_msg(format!("{e:#}"), true),
        }
    }

    fn reload_terminal(&mut self) {
        let Some(api) = self.api.clone() else { return };
        if let Ok(Some(v)) = api.terminals() {
            let terms = v.get("terminals").and_then(|t| t.as_array()).cloned().unwrap_or_default();
            if let Some(t) = terms.iter().find(|t| vs(t, "id") == self.cfg.terminal) {
                self.tp = TerminalConf::from_json(t);
            }
        }
    }

    // ---------- top-level key dispatch ----------

    fn kind(&self) -> ScreenKind {
        match self.screen {
            Screen::Login(_) => ScreenKind::Login,
            Screen::Sale => ScreenKind::Sale,
            Screen::Payment(_) => ScreenKind::Payment,
            Screen::Done(_) => ScreenKind::Done,
            Screen::Settings(_) => ScreenKind::Settings,
            Screen::Report(_) => ScreenKind::Report,
            Screen::Hourly(_) => ScreenKind::Hourly,
        }
    }

    pub fn on_key(&mut self, k: KeyEvent) {
        if k.kind != KeyEventKind::Press {
            return;
        }
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('q')) {
            self.request_quit();
            return;
        }
        let kind = self.kind();
        match kind {
            ScreenKind::Login => self.key_login(k),
            ScreenKind::Settings => self.key_settings(k),
            _ => {
                if !matches!(self.modal, Modal::None) {
                    return self.key_modal(k);
                }
                match kind {
                    ScreenKind::Sale => self.key_sale(k),
                    ScreenKind::Payment => self.key_payment(k),
                    ScreenKind::Report => self.key_report(k),
                    ScreenKind::Hourly => self.key_hourly(k),
                    ScreenKind::Done => self.key_done(k),
                    _ => {}
                }
            }
        }
    }

    #[cfg(test)]
    fn screen_label(&self) -> String {
        format!("{:?}", self.kind() as u8)
    }

    fn request_quit(&mut self) {
        if matches!(self.screen, Screen::Sale) && !self.lines.is_empty() {
            self.modal = Modal::Confirm(ConfirmKind::Quit);
        } else {
            self.quit = true;
        }
    }

    // ---------- sale screen ----------

    fn key_sale(&mut self, k: KeyEvent) {
        let alt = k.modifiers.contains(KeyModifiers::ALT);
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match (k.code, alt) {
            (KeyCode::F(1), _) => return self.modal = Modal::Help,
            (KeyCode::F(2), false) => return self.ask_logout(),
            (KeyCode::F(3), false) => return self.open_credit_note(),
            (KeyCode::F(4), false) => return self.freeze(),
            (KeyCode::F(5), false) => return self.resume_latest(),
            (KeyCode::F(6), false) => return self.open_customer(),
            (KeyCode::F(7), false) => return self.open_invoice_search(),
            (KeyCode::F(8), false) => return self.open_hourly(),
            (KeyCode::F(9), false) => return self.open_report(),
            (KeyCode::F(12), false) => return self.totalize(),
            (KeyCode::Char('o') | KeyCode::Char('O'), true) => return self.modal = Modal::Menu(0),
            (KeyCode::F(2), true) => return self.modal = Modal::Consult { input: String::new(), result: vec![] },
            (KeyCode::F(3), true) => return self.modal = Modal::Preview,
            (KeyCode::F(5), true) => return self.open_pending(),
            (KeyCode::F(6), true) => return self.modal = Modal::AdvanceMenu(0),
            (KeyCode::F(7), true) => {
                self.focus = Focus::Lookup;
                return;
            }
            (KeyCode::F(10), true) => return self.modal = Modal::Menu(0),
            (KeyCode::F(12), true) => return self.modal = Modal::Confirm(ConfirmKind::CancelSale),
            _ => {}
        }
        match self.focus {
            Focus::Lookup => match k.code {
                KeyCode::Enter => self.submit_lookup(),
                KeyCode::Esc => self.lookup.clear(),
                KeyCode::Backspace => {
                    self.lookup.pop();
                }
                KeyCode::Tab | KeyCode::Down if !self.lines.is_empty() => self.focus = Focus::Lines,
                KeyCode::Char(c) if !ctrl && !alt => self.lookup.push(c),
                _ => {}
            },
            Focus::Lines => match k.code {
                KeyCode::Up => self.line_sel = self.line_sel.saturating_sub(1),
                KeyCode::Down => {
                    if self.line_sel + 1 < self.lines.len() {
                        self.line_sel += 1;
                    }
                }
                KeyCode::Home => self.line_sel = 0,
                KeyCode::End => self.line_sel = self.lines.len().saturating_sub(1),
                KeyCode::Enter => self.open_line_form(),
                KeyCode::Delete | KeyCode::Backspace => {
                    if !self.lines.is_empty() {
                        self.modal = Modal::Confirm(ConfirmKind::DeleteLine);
                    }
                }
                KeyCode::Insert => self.duplicate_line(),
                KeyCode::Char('d') if ctrl => self.duplicate_line(),
                KeyCode::Esc | KeyCode::Tab => self.focus = Focus::Lookup,
                // A scanner never has to care where focus was: printable input goes to the lookup.
                KeyCode::Char(c) if !ctrl && !alt => {
                    self.focus = Focus::Lookup;
                    self.lookup.push(c);
                }
                _ => {}
            },
        }
    }

    fn ask_logout(&mut self) {
        if self.lines.is_empty() {
            self.logout();
        } else {
            self.modal = Modal::Confirm(ConfirmKind::Logout);
        }
    }

    fn submit_lookup(&mut self) {
        let q = self.lookup.trim().to_string();
        if q.is_empty() {
            return;
        }
        let Some(api) = self.api() else { return };
        self.drain = true;
        // Order: product barcode, product ref, thirdparty barcode (customer card), text search.
        let found = (|| -> Result<Lookup> {
            if let Some(p) = api.product_by_barcode(&q)? {
                return Ok(Lookup::Products(vec![p]));
            }
            if let Some(p) = api.product_by_ref(&q)? {
                return Ok(Lookup::Products(vec![p]));
            }
            // Non-fatal: the endpoint may be unavailable when the barcode module is off.
            if let Some(c) = api.thirdparty_by_barcode(&q).ok().flatten() {
                return Ok(Lookup::Customer(c));
            }
            Ok(Lookup::Products(api.search_products(&q)?))
        })();
        match found {
            Err(e) => self.err(e),
            Ok(Lookup::Customer(c)) => {
                self.info(format!("Cliente: {}", c.name));
                self.apply_customer(Some(c));
                self.lookup.clear();
            }
            Ok(Lookup::Products(v)) if v.is_empty() => self.warn(format!("No se encontró «{q}»")),
            Ok(Lookup::Products(mut v)) if v.len() == 1 => {
                let p = v.remove(0);
                self.add_product(p);
            }
            Ok(Lookup::Products(v)) => self.modal = Modal::Results { items: v, sel: 0 },
        }
    }

    /// Sets the customer, its price level and its default discount % on every line. Advances
    /// belong to a thirdparty, so they are dropped when the customer changes.
    pub(crate) fn apply_customer(&mut self, c: Option<Customer>) {
        if let (Some(api), Some(c)) = (&self.api, &c) {
            api.set_price_level(c.price_level);
        }
        if let Some(c) = &c {
            for l in &mut self.lines {
                l.discount_pct = c.remise_percent;
            }
        }
        let changed = self.customer.as_ref().map(|x| x.id) != c.as_ref().map(|x| x.id);
        if changed && !self.credits.is_empty() {
            self.credits.clear();
            self.warn("Cambió el cliente: se quitaron los anticipos aplicados");
        }
        self.customer = c;
    }

    fn add_product(&mut self, p: Product) {
        if !p.for_sale {
            self.warn(format!("{} no está disponible para la venta", p.reference));
            return;
        }
        let label = p.label.clone();
        // TAKEPOS_GROUP_SAME_PRODUCT: merge repeated scans into one line.
        let existing = if self.tp.group_same { self.lines.iter().position(|l| l.product.id == p.id && !l.keep_separate) } else { None };
        let new_qty = existing.map(|i| self.lines[i].qty + 1.0).unwrap_or(1.0);
        // TAKEPOS_QTY_IN_STOCK: refuse to sell more than `stock_reel`.
        if self.tp.qty_in_stock && p.kind == 0 {
            if let Some(api) = self.api.clone() {
                if let Ok(Some(x)) = api.product_by_id(p.id, true) {
                    if let Some(s) = x.stock {
                        if new_qty > s {
                            self.warn(format!("Stock insuficiente de {} (📦 {s})", p.reference));
                            return;
                        }
                    }
                }
            }
        }
        match existing {
            Some(i) => {
                self.lines[i].qty = new_qty;
                self.line_sel = i;
            }
            None => {
                let pct = self.customer.as_ref().map(|c| c.remise_percent).unwrap_or(0.0);
                self.lines.push(SaleLine { product: p, qty: 1.0, discount_pct: pct, discount_amt: 0.0, keep_separate: false });
                self.line_sel = self.lines.len() - 1;
            }
        }
        self.lookup.clear();
        self.focus = Focus::Lookup; // focus returns to the lookup field
        self.info(format!("Agregado: {label}"));
    }

    fn duplicate_line(&mut self) {
        if let Some(l) = self.lines.get(self.line_sel).cloned() {
            let mut d = l;
            d.keep_separate = true;
            self.lines[self.line_sel].keep_separate = true;
            self.lines.insert(self.line_sel + 1, d);
            self.line_sel += 1;
            self.info("Línea duplicada");
        }
    }

    pub(crate) fn reset_sale(&mut self) {
        self.lines.clear();
        self.line_sel = 0;
        self.lookup.clear();
        self.focus = Focus::Lookup;
        self.draft_id = None;
        self.credits.clear();
        let d = self.default_customer.clone();
        self.apply_customer(d);
    }

    pub fn totals(&self) -> (f64, f64, f64) {
        let ht: f64 = self.lines.iter().map(|l| l.ht()).sum();
        let tva: f64 = self.lines.iter().map(|l| l.tva()).sum();
        (rd(ht), rd(tva), rd(ht + tva))
    }

    pub fn credits_total(&self) -> f64 {
        rd(self.credits.iter().map(|c| c.amount_ttc).sum())
    }

    // ---------- line form: quantity + monetary discount ----------

    fn open_line_form(&mut self) {
        let Some(l) = self.lines.get(self.line_sel) else { return };
        let qty = if l.qty.fract() == 0.0 { format!("{}", l.qty as i64) } else { format!("{}", l.qty) };
        let disc = if l.discount_amt > 0.0 { format!("{}", l.discount_amt) } else { String::new() };
        let min = if l.product.price_min_ht > 0.0 { format!("  ·  precio mínimo: {}", money(rd(l.product.price_min_ht * (1.0 + l.product.vat / 100.0)))) } else { String::new() };
        let hint = format!("{}{}", l.product.label, min);
        self.modal = Modal::Form(Form::new(
            FormKind::Line,
            "Línea: cantidad y descuento",
            &hint,
            &[("Cantidad", qty, true), ("Descuento $ (IVA incl.)", disc, true)],
        ));
    }

    /// Validates and applies the line form. Err(form) keeps the dialog open.
    pub(crate) fn submit_line_form(&mut self, f: Form) -> Option<Modal> {
        let Some(line) = self.lines.get(self.line_sel).cloned() else { return None };
        let Some(qty) = parse_qty(&f.values[0]) else {
            self.warn("Cantidad inválida (debe ser > 0)");
            return Some(Modal::Form(f));
        };
        let raw = if f.values[1].trim().is_empty() { Some(0.0) } else { parse_amount(&f.values[1]) };
        let Some(raw) = raw.filter(|v| *v >= 0.0) else {
            self.warn("Descuento inválido");
            return Some(Modal::Form(f));
        };
        let step = self.cfg.discount_step;
        let amt = if step > 0.0 { (raw / step).round() * step } else { raw };
        let gross = line.product.price_ht * (1.0 + line.product.vat / 100.0) * qty;
        if amt > 0.0 {
            if amt > gross + 0.005 {
                self.warn(format!("El descuento no puede superar el valor de la línea ({})", money(rd(gross))));
                return Some(Modal::Form(f));
            }
            // The discount must not push the unit price below the product's minimum price.
            let unit_net = line.product.price_ht * (1.0 - amt / gross);
            if line.product.price_min_ht > 0.0 && unit_net + 1e-9 < line.product.price_min_ht {
                let min_ttc = rd(line.product.price_min_ht * (1.0 + line.product.vat / 100.0));
                self.warn(format!("El descuento supera el precio mínimo ({} c/u)", money(min_ttc)));
                return Some(Modal::Form(f));
            }
        }
        if let Some(l) = self.lines.get_mut(self.line_sel) {
            l.qty = qty;
            l.discount_amt = amt;
        }
        if (amt - raw).abs() > 1e-9 {
            self.info(format!("Descuento redondeado a {} (múltiplos de {})", money(amt), money(step)));
        } else {
            self.info("Línea actualizada");
        }
        None
    }

    // ---------- modals ----------

    fn key_modal(&mut self, k: KeyEvent) {
        let modal = std::mem::replace(&mut self.modal, Modal::None);
        let keep = match modal {
            Modal::None => None,
            Modal::Help | Modal::Preview => {
                if matches!(k.code, KeyCode::Esc | KeyCode::Enter | KeyCode::F(1)) {
                    None
                } else {
                    Some(modal)
                }
            }
            Modal::Menu(sel) => self.modal_menu(k, sel),
            Modal::Results { items, sel } => self.modal_results(k, items, sel),
            Modal::Form(f) => self.modal_form(k, f),
            Modal::Confirm(kind) => self.modal_confirm(k, kind),
            Modal::Customer { query, items, sel, dirty, new_name } => self.modal_customer(k, query, items, sel, dirty, new_name),
            Modal::Drafts { items, sel, kind } => self.modal_drafts(k, items, sel, kind),
            Modal::Consult { input, result } => self.modal_consult(k, input, result),
            Modal::AdvanceMenu(sel) => self.modal_advance_menu(k, sel),
            Modal::AdvanceTerms { form, items, sel, total, initial, concept } => self.modal_advance_terms(k, *form, items, sel, total, initial, concept),
            Modal::Credits { items, sel } => self.modal_credits(k, items, sel),
            Modal::CreditNote(d) => self.modal_credit_note(k, d),
            Modal::Invoice(v) => self.modal_invoice(k, v),
        };
        // Handlers may open a different modal themselves; only restore if they left it empty.
        if matches!(self.modal, Modal::None) {
            if let Some(m) = keep {
                self.modal = m;
            }
        }
    }

    pub(crate) fn move_sel(code: KeyCode, sel: usize, len: usize) -> usize {
        match code {
            KeyCode::Up => sel.saturating_sub(1),
            KeyCode::Down if sel + 1 < len => sel + 1,
            KeyCode::Home => 0,
            KeyCode::End => len.saturating_sub(1),
            _ => sel,
        }
    }

    fn modal_form(&mut self, k: KeyEvent, mut f: Form) -> Option<Modal> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let n = f.values.len();
        match k.code {
            KeyCode::Esc => return None,
            KeyCode::Tab | KeyCode::Down => f.idx = (f.idx + 1) % n,
            KeyCode::BackTab | KeyCode::Up => f.idx = (f.idx + n - 1) % n,
            KeyCode::Backspace => {
                f.values[f.idx].pop();
            }
            KeyCode::Char(c) if !ctrl => {
                if !f.numeric[f.idx] || c.is_ascii_digit() || c == '.' || c == ',' {
                    f.values[f.idx].push(c);
                }
            }
            KeyCode::Enter => {
                // On multi-field forms Enter on a non-last field moves forward; on the last it submits.
                if f.idx + 1 < n && !matches!(f.kind, FormKind::Line | FormKind::InvoiceSearch) {
                    f.idx += 1;
                } else {
                    return self.submit_form(f);
                }
            }
            _ => {}
        }
        Some(Modal::Form(f))
    }

    fn modal_menu(&mut self, k: KeyEvent, mut sel: usize) -> Option<Modal> {
        let mut run = None;
        match k.code {
            KeyCode::Esc => return None,
            KeyCode::Enter => run = Some(sel),
            KeyCode::Char(c) if c.is_ascii_digit() => {
                let n = c.to_digit(10).unwrap() as usize;
                if n >= 1 && n <= MENU.len() {
                    run = Some(n - 1);
                }
            }
            c => sel = Self::move_sel(c, sel, MENU.len()),
        }
        let Some(i) = run else { return Some(Modal::Menu(sel)) };
        match i {
            0 => self.modal = Modal::Consult { input: String::new(), result: vec![] },
            1 => self.modal = Modal::Preview,
            2 => self.open_drafts(),
            3 => self.open_invoice_search(),
            4 => self.open_pending(),
            5 => self.open_hourly(),
            6 => self.open_report(),
            7 => self.modal = Modal::AdvanceMenu(0),
            8 => self.open_credit_note(),
            9 => self.open_settings(),
            10 => self.ask_logout(),
            11 => self.modal = Modal::Confirm(ConfirmKind::CancelSale),
            _ => self.request_quit(),
        }
        None
    }

    fn modal_results(&mut self, k: KeyEvent, items: Vec<Product>, sel: usize) -> Option<Modal> {
        match k.code {
            KeyCode::Esc => None, // the typed query stays in the lookup field for correction
            KeyCode::Enter => {
                if let Some(p) = items.get(sel).cloned() {
                    self.add_product(p);
                }
                None
            }
            c => {
                let sel = Self::move_sel(c, sel, items.len());
                Some(Modal::Results { items, sel })
            }
        }
    }

    fn modal_confirm(&mut self, k: KeyEvent, kind: ConfirmKind) -> Option<Modal> {
        // Enter deliberately does nothing: destructive actions need an explicit S/Y.
        match k.code {
            KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                match kind {
                    ConfirmKind::DeleteLine => {
                        if self.line_sel < self.lines.len() {
                            self.lines.remove(self.line_sel);
                        }
                        self.line_sel = self.line_sel.min(self.lines.len().saturating_sub(1));
                        if self.lines.is_empty() {
                            self.focus = Focus::Lookup;
                        }
                        self.info("Línea eliminada");
                    }
                    ConfirmKind::CancelSale => self.cancel_sale(),
                    ConfirmKind::Quit => self.quit = true,
                    ConfirmKind::Logout => {
                        self.cancel_sale();
                        self.logout();
                    }
                    ConfirmKind::OpenCash => {
                        self.modal = Modal::Form(Form::new(
                            FormKind::CashOpen,
                            "Apertura de caja",
                            "Efectivo con el que inicia el día",
                            &[("Monto de apertura", String::new(), true)],
                        ));
                    }
                }
                None
            }
            KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => None,
            _ => Some(Modal::Confirm(kind)),
        }
    }

    fn cancel_sale(&mut self) {
        if let (Some(id), Some(api)) = (self.draft_id, self.api.clone()) {
            if let Err(e) = api.delete_invoice(id) {
                self.warn(format!("Venta anulada localmente; no se pudo borrar el borrador {id}: {e:#}"));
                self.reset_sale();
                return;
            }
        }
        self.reset_sale();
        self.info("Venta anulada");
    }

    // ----- customer (F6) -----

    fn open_customer(&mut self) {
        self.modal = Modal::Customer { query: String::new(), items: vec![], sel: 0, dirty: true, new_name: None };
    }

    fn modal_customer(
        &mut self,
        k: KeyEvent,
        mut query: String,
        mut items: Vec<Customer>,
        mut sel: usize,
        mut dirty: bool,
        mut new_name: Option<String>,
    ) -> Option<Modal> {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(name) = new_name.as_mut() {
            match k.code {
                KeyCode::Esc => new_name = None,
                KeyCode::Backspace => {
                    name.pop();
                }
                KeyCode::Enter => {
                    let n = name.trim().to_string();
                    if n.is_empty() {
                        self.warn("Nombre requerido");
                    } else if let Some(api) = self.api() {
                        self.drain = true;
                        match api.create_customer(&n) {
                            Ok(c) => {
                                self.info(format!("Cliente creado: {}", c.name));
                                self.apply_customer(Some(c));
                                return None;
                            }
                            Err(e) => self.err(e),
                        }
                    }
                }
                KeyCode::Char(c) if !ctrl => name.push(c),
                _ => {}
            }
            return Some(Modal::Customer { query, items, sel, dirty, new_name });
        }
        match k.code {
            KeyCode::Esc => return None, // cancelling never touches the sale
            KeyCode::Char('n') if ctrl => new_name = Some(query.clone()),
            KeyCode::Backspace => {
                query.pop();
                dirty = true;
            }
            KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => sel = Self::move_sel(k.code, sel, items.len()),
            KeyCode::Enter => {
                if !dirty && !items.is_empty() {
                    let c = items.get(sel).cloned();
                    self.info(format!("Cliente: {}", c.as_ref().map(|c| c.name.clone()).unwrap_or_default()));
                    self.apply_customer(c);
                    return None;
                }
                if let Some(api) = self.api() {
                    self.drain = true;
                    match api.search_customers(&query) {
                        Ok(v) => {
                            if v.is_empty() {
                                self.warn("Sin resultados (Ctrl+N para crear cliente)");
                            }
                            items = v;
                            sel = 0;
                            dirty = false;
                        }
                        Err(e) => self.err(e),
                    }
                }
            }
            KeyCode::Char(c) if !ctrl => {
                query.push(c);
                dirty = true;
            }
            _ => {}
        }
        Some(Modal::Customer { query, items, sel, dirty, new_name })
    }

    // ----- consult (Alt+F2): product lookup with stock -----

    fn modal_consult(&mut self, k: KeyEvent, mut input: String, mut result: Vec<String>) -> Option<Modal> {
        match k.code {
            KeyCode::Esc => return None,
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) if !k.modifiers.contains(KeyModifiers::CONTROL) => input.push(c),
            KeyCode::Enter => {
                let q = input.trim().to_string();
                if !q.is_empty() {
                    if let Some(api) = self.api() {
                        self.drain = true;
                        result = match resolve(&api, &q) {
                            Err(e) => vec![format!("Error: {e:#}")],
                            Ok(v) if v.is_empty() => vec![format!("Sin resultados para «{q}»")],
                            Ok(v) => v
                                .iter()
                                .take(6)
                                .map(|p| {
                                    let mut p = p.clone();
                                    if p.stock.is_none() {
                                        p.stock = api.product_by_id(p.id, true).ok().flatten().and_then(|x| x.stock);
                                    }
                                    format!("{} │ {} │ {} │ {}", p.reference, p.label, money(p.price_ttc()), stock_label(&p))
                                })
                                .collect(),
                        };
                        input.clear();
                    }
                }
            }
            _ => {}
        }
        Some(Modal::Consult { input, result })
    }

    // ---------- freeze / resume (F4 / F5) ----------

    /// Creates a fresh draft from the local sale (header like TakePOS, lines one by one, exact
    /// monetary discounts through the backend), then replaces the previous draft and applies
    /// advances when advance_mode = line. On any failure the new draft is deleted.
    pub(crate) fn persist_draft(&mut self, api: &Api, cust: &Customer) -> Result<i64> {
        let note = format!("takepos-tui | cajero: {} ({})", self.user.name, self.user.id);
        let new_id = api.create_invoice(&Api::invoice_body(cust.id, 0, &self.cfg.terminal, &note, None))?;
        let step = self.cfg.discount_step;
        let backend = self.backend;
        let built = (|| -> Result<()> {
            for l in &self.lines {
                let exact = l.discount_amt > 0.0 && backend;
                let lid = api.add_line(new_id, &Api::sale_line_body(l, !exact))?;
                if exact {
                    api.line_discount(new_id, lid, l.discount_amt, step)?.ok_or_else(|| anyhow!("takeposext no disponible para aplicar el descuento"))?;
                }
            }
            Ok(())
        })();
        if let Err(e) = built {
            let _ = api.delete_invoice(new_id);
            return Err(e);
        }
        // Deleting the old draft releases the advances it had consumed.
        if let Some(old) = self.draft_id.take() {
            let _ = api.delete_invoice(old);
        }
        if self.cfg.advance_mode == AdvanceMode::Line {
            for c in &self.credits {
                if let Err(e) = api.use_discount(new_id, c.id) {
                    let _ = api.delete_invoice(new_id);
                    return Err(e);
                }
            }
        }
        self.draft_id = Some(new_id);
        Ok(new_id)
    }

    fn freeze(&mut self) {
        if self.lines.is_empty() {
            return self.warn("No hay nada que congelar");
        }
        let Some(cust) = self.customer.clone() else {
            self.warn("Asocie un cliente (F6) antes de congelar");
            return self.open_customer();
        };
        let Some(api) = self.api() else { return };
        self.drain = true;
        match self.persist_draft(&api, &cust) {
            Ok(id) => {
                let r = api.get_invoice(id).map(|v| vs(&v, "ref")).unwrap_or_default();
                let keep = self.draft_id.take(); // the draft stays on the server
                self.reset_sale();
                let _ = keep;
                self.info(format!("Venta congelada: {r}"));
            }
            Err(e) => self.err(e),
        }
    }

    fn resume_latest(&mut self) {
        if !self.lines.is_empty() {
            return self.warn("Congele o anule la venta actual antes de recuperar otra");
        }
        let Some(api) = self.api() else { return };
        self.drain = true;
        match api.list_drafts(1, &self.cfg.terminal) {
            Ok(v) => match v.first() {
                Some(inv) => {
                    let id = vi(inv, "id");
                    self.load_draft(&api, id);
                }
                None => self.warn("No hay ventas congeladas"),
            },
            Err(e) => self.err(e),
        }
    }

    pub(crate) fn open_drafts(&mut self) {
        let Some(api) = self.api() else { return };
        match api.list_drafts(20, &self.cfg.terminal) {
            Ok(v) if !v.is_empty() => {
                let items = v.iter().map(|i| Draft { id: vi(i, "id"), reference: vs(i, "ref"), customer_id: vi(i, "socid"), total: vf(i, "total_ttc"), due_ts: invoice_due_ts(i) }).collect();
                self.modal = Modal::Drafts { items, sel: 0, kind: DraftKind::Frozen };
            }
            Ok(_) => self.warn("No hay ventas congeladas"),
            Err(e) => self.err(e),
        }
    }

    fn modal_drafts(&mut self, k: KeyEvent, items: Vec<Draft>, sel: usize, kind: DraftKind) -> Option<Modal> {
        match k.code {
            KeyCode::Esc => None,
            KeyCode::Enter => {
                let Some(d) = items.get(sel) else { return None };
                let id = d.id;
                match kind {
                    DraftKind::Frozen => {
                        if !self.lines.is_empty() {
                            self.warn("Congele o anule la venta actual primero");
                            return None;
                        }
                        if let Some(api) = self.api() {
                            self.drain = true;
                            self.load_draft(&api, id);
                        }
                    }
                    DraftKind::CreditSource => self.start_credit_note(id),
                    DraftKind::Pending => self.start_pending_payment(id),
                    DraftKind::Search => self.open_invoice(id),
                }
                None
            }
            c => {
                let sel = Self::move_sel(c, sel, items.len());
                Some(Modal::Drafts { items, sel, kind })
            }
        }
    }

    pub(crate) fn load_draft(&mut self, api: &Api, id: i64) {
        let inv = match api.get_invoice(id) {
            Ok(v) => v,
            Err(e) => return self.err(e),
        };
        let mut lines = vec![];
        let mut credits = vec![];
        if let Some(arr) = inv.get("lines").and_then(|l| l.as_array()) {
            for l in arr {
                // Extra lines created by usediscount are advances, not goods.
                let rid = vi(l, "fk_remise_except");
                if rid > 0 {
                    credits.push(Credit { id: rid, amount_ttc: -vf(l, "total_ttc"), reference: vs(l, "desc"), description: vs(l, "desc") });
                    continue;
                }
                let mut label = vs(l, "product_label");
                if label.is_empty() {
                    label = vs(l, "desc");
                }
                let pct = vf(l, "remise_percent");
                let ht = vf(l, "subprice");
                let vat = vf(l, "tva_tx");
                let qty = vf(l, "qty");
                // Resumed lines keep their percentage; convert it back to the monetary form.
                let gross = ht * (1.0 + vat / 100.0) * qty;
                lines.push(SaleLine {
                    product: Product {
                        id: vi(l, "fk_product"),
                        reference: vs(l, "product_ref"),
                        label,
                        price_ht: ht,
                        price_min_ht: 0.0,
                        vat,
                        kind: vi(l, "product_type"),
                        barcode: String::new(),
                        description: vs(l, "desc"),
                        for_sale: true,
                        stock: None,
                    },
                    qty,
                    discount_pct: 0.0,
                    discount_amt: if pct > 0.0 { rd(gross * pct / 100.0) } else { 0.0 },
                    keep_separate: true,
                });
            }
        }
        if lines.is_empty() {
            return self.warn("El borrador no tiene líneas");
        }
        let cust = api.thirdparty(vi(&inv, "socid")).ok().flatten().or_else(|| self.default_customer.clone());
        if let Some(c) = &cust {
            api.set_price_level(c.price_level);
        }
        self.customer = cust;
        self.lines = lines;
        self.credits = credits;
        self.line_sel = 0;
        self.draft_id = Some(id);
        self.focus = Focus::Lookup;
        self.info(format!("Venta recuperada: {} — verifique líneas y totales", vs(&inv, "ref")));
    }

    // ---------- totalize & payment (F12) ----------

    fn totalize(&mut self) {
        if self.lines.is_empty() {
            return self.warn("No hay líneas para totalizar");
        }
        let Some(cust) = self.customer.clone() else {
            self.warn("Asocie un cliente (F6) antes de totalizar");
            return self.open_customer();
        };
        // TAKEPOS_FORBID_SALES_TO_DEFAULT_CUSTOMER
        if self.tp.forbid_default_customer && Some(cust.id) == self.default_customer.as_ref().map(|c| c.id) {
            self.warn("Este terminal no permite vender al cliente por defecto: elija otro (F6)");
            return self.open_customer();
        }
        let (_, _, lines_total) = self.totals();
        let credits = self.credits_total();
        if credits > lines_total + 0.005 {
            return self.warn(format!("Los anticipos aplicados ({}) superan el total ({}): quite alguno (Alt+F6)", money(credits), money(lines_total)));
        }
        let Some(api) = self.api() else { return };
        self.drain = true;
        let id = match self.persist_draft(&api, &cust) {
            Ok(id) => id,
            Err(e) => return self.err(e),
        };
        let inv = match api.get_invoice(id) {
            Ok(v) => v,
            Err(e) => return self.err(e),
        };
        let server_total = vf(&inv, "total_ttc");
        let methods = match self.pay_setup(&api) {
            Ok(x) => x,
            Err(e) => return self.err(e),
        };
        let line_mode = self.cfg.advance_mode == AdvanceMode::Line;
        let expected = rd(lines_total - if line_mode { credits } else { 0.0 });
        let error = if (server_total - expected).abs() > 0.51 * 10f64.powi(-(decimals() as i32)).max(0.01) + 0.01 {
            Some(format!("Aviso: total del servidor {} difiere del local {}; se usa el del servidor.", money(server_total), money(expected)))
        } else {
            None
        };
        self.screen = Screen::Payment(Payment {
            invoice_id: id,
            total: server_total,
            credits: if line_mode { 0.0 } else { credits },
            remain: server_total,
            methods,
            sel: 0,
            stage: PayStage::Choose,
            tender: String::new(),
            reference: String::new(),
            validated: false,
            from_sale: true,
            made: vec![],
            note: None,
            error,
            socid: cust.id,
            customer: cust.name.clone(),
            credit: cust.credit,
            terms: vec![],
            term_sel: 0,
            discounts: vec![],
            disc_sel: 0,
            disc_amount: String::new(),
            disc_pick: None,
            refund: false,
            condition: invoice_terms(&inv),
            term_id: vi(&inv, "cond_reglement_id"),
            due_ts: invoice_due_ts(&inv),
            kind: 0,
        });
    }

    /// Payment methods of this terminal, each one with the account the backend pairs it with.
    /// Nothing is fixed in the configuration: change the pairing in TakePOS and the next login
    /// picks it up. Methods without an account are not offered (Dolibarr would reject them).
    pub(crate) fn pay_setup(&mut self, api: &Api) -> Result<Vec<PayMethod>> {
        if let Some(c) = &self.pay_cache {
            return Ok(c.clone());
        }
        let accounts = api.terminal_payments(&self.cfg.terminal)?;
        if accounts.is_empty() {
            return Err(anyhow!(
                "El terminal {} no tiene métodos de pago con caja/cuenta configurada: asígnelos al terminal en TakePOS",
                self.cfg.terminal
            ));
        }
        // `paymentid` of the payment calls is the id of the Dolibarr payment dictionary, which the
        // terminal endpoint does not carry: it is looked up by code.
        let ids = api.payment_types()?;
        let mut out = vec![];
        let mut unknown = vec![];
        for a in accounts {
            let Some((id, _, _)) = ids.iter().find(|(_, c, _)| c.eq_ignore_ascii_case(&a.code)) else {
                unknown.push(a.code.clone());
                continue;
            };
            let label = if a.bank_label.is_empty() { a.label.clone() } else { format!("{}/{}", a.label, a.bank_label) };
            out.push(PayMethod { id: *id, label, bank_id: a.bank_id, bank_label: a.bank_label, cash: a.cash });
        }
        if out.is_empty() {
            return Err(anyhow!("Los métodos del terminal ({}) no están en el diccionario de pagos de Dolibarr", unknown.join(", ")));
        }
        self.pay_cache = Some(out.clone());
        Ok(out)
    }

    fn key_payment(&mut self, k: KeyEvent) {
        let mut p = match std::mem::replace(&mut self.screen, Screen::Sale) {
            Screen::Payment(p) => p,
            other => {
                self.screen = other;
                return;
            }
        };
        let mut done: Option<Done> = None;
        let cash = p.methods.get(p.sel).map(|m| m.cash).unwrap_or(false);
        match p.stage {
            PayStage::Choose => match k.code {
                KeyCode::Up => p.sel = p.sel.saturating_sub(1),
                KeyCode::Down if p.sel + 1 < p.methods.len() => p.sel += 1,
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let n = c.to_digit(10).unwrap() as usize;
                    if n >= 1 && n <= p.methods.len() {
                        p.sel = n - 1;
                    }
                }
                KeyCode::Char('v') | KeyCode::Char('V') => {
                    // Validate without collecting anything (draft) or only fix the payment term (the
                    // invoice is already validated): both need the dictionary of payment terms.
                    p.note = None;
                    p.error = None;
                    if p.refund {
                        p.error = Some("La nota crédito ya está validada: solo se reembolsa (D aplica un crédito)".into());
                    } else {
                        if p.terms.is_empty() {
                            match self.api().map(|api| api.payment_terms()) {
                                Some(Ok(list)) => p.terms = Self::term_list(list),
                                Some(Err(e)) => p.error = Some(format!("{e:#}")),
                                None => p.error = Some("Sin sesión: vuelva a iniciar sesión".into()),
                            }
                        }
                        if p.error.is_none() {
                            // The invoice may already carry the term of the thirdparty: preselect it,
                            // and a draft then only asks to confirm. A validated invoice always opens
                            // the list, because there the point is to change it.
                            let current = if p.term_id > 0 { p.terms.iter().position(|t| t.id == p.term_id) } else { None };
                            p.term_sel = current.unwrap_or(0);
                            p.stage = if p.validated || current.is_none() { PayStage::NoPayTerms } else { PayStage::NoPayConfirm };
                        }
                    }
                }
                KeyCode::Char('i') | KeyCode::Char('I') => {
                    // Summary of the invoice being paid (lines, payments, terms) with its print
                    // option; Esc comes back to this screen with the payment as it was.
                    p.note = None;
                    p.error = None;
                    self.open_invoice_readonly(p.invoice_id);
                }
                KeyCode::Char('d') | KeyCode::Char('D') => {
                    // Apply one of the thirdparty's fixed-amount credits (advance / credit note).
                    p.note = None;
                    p.error = None;
                    if p.socid == 0 {
                        p.error = Some("La factura no tiene cliente: no hay descuentos que aplicar".into());
                    } else {
                        match self.api().map(|api| api.credits(p.socid)) {
                            Some(Ok(list)) => {
                                let items: Vec<Credit> = list.into_iter().filter(|x| !self.credits.iter().any(|a| a.id == x.id)).collect();
                                if items.is_empty() {
                                    p.error = Some("El cliente no tiene descuentos/créditos disponibles".into());
                                } else {
                                    p.discounts = items;
                                    p.disc_sel = 0;
                                    p.stage = PayStage::DiscountPick;
                                }
                            }
                            Some(Err(e)) => p.error = Some(format!("{e:#}")),
                            None => return,
                        }
                    }
                }
                KeyCode::Enter => {
                    p.note = None;
                    if p.due() <= 0.005 {
                        // Advances cover the whole invoice: nothing to collect.
                        done = self.pay_amount(&mut p, 0.0, None);
                    } else {
                        p.stage = PayStage::Amount;
                        p.tender.clear();
                        p.error = None;
                    }
                }
                KeyCode::Esc => {
                    if p.validated && p.from_sale {
                        p.stage = PayStage::ConfirmLeave;
                    } else {
                        self.screen = Screen::Sale; // a draft stays on the server; a pending invoice is untouched
                        self.info("Regresó a la venta");
                        return;
                    }
                }
                _ => {}
            },
            PayStage::Amount => match k.code {
                KeyCode::Esc => {
                    p.stage = PayStage::Choose;
                    p.tender.clear();
                    p.error = None;
                }
                KeyCode::Backspace => {
                    p.tender.pop();
                }
                KeyCode::Char(c) if c.is_ascii_digit() || c == '.' || c == ',' => p.tender.push(c),
                KeyCode::Enter => {
                    if p.tender.trim().is_empty() {
                        // Empty amount = the whole balance, but ask first.
                        p.stage = PayStage::ConfirmFull;
                        p.error = None;
                    } else {
                        match parse_amount(&p.tender) {
                            None => p.error = Some("Monto inválido".into()),
                            Some(a) if a <= 0.0 => p.error = Some("El monto debe ser mayor que 0".into()),
                            Some(a) => {
                                let due = p.due();
                                if a > due + 0.005 && !cash {
                                    p.error = Some(format!("El monto excede el saldo ({}): solo el efectivo admite cambio", money(due)));
                                } else {
                                    done = self.pay_amount(&mut p, rd(a.min(due)), if cash { Some(a) } else { None });
                                }
                            }
                        }
                    }
                }
                _ => {}
            },
            PayStage::ConfirmFull => match k.code {
                KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let due = p.due();
                    done = self.pay_amount(&mut p, due, if cash { Some(due) } else { None });
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => p.stage = PayStage::Amount,
                _ => {}
            },
            PayStage::NoPayTerms => match k.code {
                KeyCode::Up => p.term_sel = p.term_sel.saturating_sub(1),
                KeyCode::Down if p.term_sel + 1 < p.terms.len() => p.term_sel += 1,
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let n = c.to_digit(10).unwrap_or(0) as usize;
                    if n >= 1 && n <= p.terms.len().min(9) {
                        p.term_sel = n - 1;
                    }
                }
                KeyCode::Enter => {
                    p.stage = PayStage::NoPayConfirm;
                    p.error = None;
                }
                KeyCode::Esc => {
                    p.stage = PayStage::Choose;
                    p.error = None;
                }
                _ => {}
            },
            PayStage::NoPayConfirm => match k.code {
                KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if self.pay_without_payment(&mut p) {
                        return; // the invoice is validated: screen and message are already set
                    }
                    p.stage = PayStage::NoPayTerms;
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    p.stage = PayStage::NoPayTerms;
                    p.error = None;
                }
                _ => {}
            },
            PayStage::DiscountPick => match k.code {
                KeyCode::Up => p.disc_sel = p.disc_sel.saturating_sub(1),
                KeyCode::Down if p.disc_sel + 1 < p.discounts.len() => p.disc_sel += 1,
                KeyCode::Char(c) if c.is_ascii_digit() => {
                    let n = c.to_digit(10).unwrap_or(0) as usize;
                    if n >= 1 && n <= p.discounts.len().min(9) {
                        p.disc_sel = n - 1;
                    }
                }
                KeyCode::Enter => {
                    if let Some(c) = p.discounts.get(p.disc_sel).cloned() {
                        // Never preload more than the invoice still owes: the credit is bigger, the sale is not.
                        p.disc_amount = format!("{:.2}", c.amount_ttc.min(p.due().max(0.0)));
                        p.disc_pick = Some(c);
                        p.error = None;
                        p.stage = PayStage::DiscountAmount;
                    }
                }
                KeyCode::Esc => {
                    p.stage = PayStage::Choose;
                    p.error = None;
                }
                _ => {}
            },
            PayStage::DiscountAmount => match k.code {
                KeyCode::Backspace => {
                    p.disc_amount.pop();
                }
                KeyCode::Char(c) if c.is_ascii_digit() || c == '.' || c == ',' => p.disc_amount.push(c),
                KeyCode::Enter => {
                    // The ceiling is the smaller of the credit and what the invoice still owes.
                    let max = p.disc_pick.as_ref().map(|c| c.amount_ttc).unwrap_or(0.0).min(p.due().max(0.0));
                    match parse_amount(&p.disc_amount) {
                        None => p.error = Some("Monto inválido".into()),
                        Some(a) if a <= 0.0 => p.error = Some("El monto debe ser mayor que 0".into()),
                        Some(a) if a > max + 0.005 => {
                            p.error = Some(format!("No puede superar el descuento disponible ({})", money(max)));
                        }
                        Some(a) => {
                            self.apply_discount(&mut p, a);
                        }
                    }
                }
                KeyCode::Esc => {
                    p.stage = PayStage::DiscountPick;
                    p.disc_pick = None;
                    p.error = None;
                }
                _ => {}
            },
            PayStage::ConfirmLeave => match k.code {
                KeyCode::Char('s') | KeyCode::Char('S') | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let msg = format!("Factura {} queda pendiente: saldo {} (Alt+F5 para abonar)", p.reference, money(p.due()));
                    if p.from_sale {
                        self.reset_sale();
                    }
                    self.info(msg);
                    return; // screen is already Sale
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => p.stage = PayStage::Choose,
                _ => {}
            },
        }
        match done {
            Some(mut d) => {
                if self.cfg.auto_print && self.backend {
                    self.do_print(&mut d);
                }
                self.screen = Screen::Done(d);
            }
            None => self.screen = Screen::Payment(p),
        }
    }

    /// Registers one payment of `amount` (0 = nothing to collect, advances already cover it).
    /// Idempotent per step: validation is guarded by `p.validated`, consumed advances are removed
    /// from `self.credits`, and the remaining balance is always re-read from the server, so a
    /// failed call can be retried and stacked partial payments never double count.
    /// Returns the Done screen data when the invoice is fully paid.
    fn pay_amount(&mut self, p: &mut Payment, amount: f64, tendered: Option<f64>) -> Option<Done> {
        let api = self.api()?;
        self.drain = true;
        p.error = None;
        p.note = None;
        let (mid, mlabel, bank_id, is_cash) = {
            let m = &p.methods[p.sel];
            (m.id, m.label.clone(), m.bank_id, m.cash && !p.refund)
        };
        let refund = p.refund;
        // A refund owes money back (negative remainder); an invoice owes money in. Checked again
        // after every server round trip: paying it all leaves no remainder.
        let open = |p: &Payment| if refund { p.remain < -0.005 } else { p.remain > 0.005 };
        // Checked BEFORE validating: a validated invoice can no longer be edited or deleted.
        if amount > 0.005 && bank_id <= 0 {
            p.error = Some("Este método no tiene cuenta bancaria/caja (terminal bank_accounts).".into());
            return None;
        }
        if !p.validated {
            let wh = if self.tp.no_decrease_stock { 0 } else { self.cfg.default_warehouse_id.or(self.tp.warehouse).unwrap_or(0) };
            match api.validate_invoice(p.invoice_id, wh) {
                Ok(()) => {
                    p.validated = true;
                    self.draft_id = None;
                    p.reference = api.get_invoice(p.invoice_id).map(|v| vs(&v, "ref")).unwrap_or_default();
                }
                Err(e) => {
                    p.error = Some(format!("No se pudo validar la factura: {e:#}"));
                    return None;
                }
            }
        }
        // advance_mode = payment: apply the advances as payments of the validated invoice.
        if p.from_sale && self.cfg.advance_mode == AdvanceMode::Payment {
            for c in self.credits.clone() {
                match api.use_credit_note(p.invoice_id, c.id) {
                    Ok(()) => self.credits.retain(|x| x.id != c.id),
                    Err(e) => {
                        p.error = Some(format!("No se pudo aplicar el anticipo {}: {e:#}. Enter reintenta.", c.reference));
                        return None;
                    }
                }
            }
        }
        p.credits = 0.0;
        let paid_flag = match self.refresh_payment(&api, p) {
            Ok(f) => f,
            Err(e) => {
                p.error = Some(format!("{e:#}"));
                return None;
            }
        };
        let mut paid_flag = paid_flag;
        if open(p) && amount > 0.005 {
            let pay = rd(amount.min(p.due()));
            let before = p.remain;
            if let Err(e) = api.add_payment_amount(p.invoice_id, mid, bank_id, &p.reference, pay) {
                p.error = Some(format!("Pago NO registrado: {e:#}. Enter reintenta."));
                return None;
            }
            paid_flag = match self.refresh_payment(&api, p) {
                Ok(f) => f,
                Err(e) => {
                    p.error = Some(format!("Pago enviado pero no se pudo releer la factura: {e:#}"));
                    return None;
                }
            };
            // What the server really took (it could differ from what was asked).
            let applied = if refund { rd((before - p.remain).abs()) } else { rd(before - p.remain) };
            p.made.push((mlabel.clone(), applied));
            if (applied - pay).abs() > 0.01 {
                p.error = Some(format!("Aviso: el servidor registró {} y no {}", money(applied), money(pay)));
            }
        } else if open(p) && amount <= 0.005 {
            p.error = Some(format!("Queda un saldo de {} tras aplicar los anticipos: elija un método de pago", money(p.due())));
            p.stage = PayStage::Choose;
            return None;
        }
        if open(p) {
            p.stage = PayStage::Choose;
            p.tender.clear();
            p.note = Some(if refund {
                format!(
                    "Reembolso registrado. Devuelto {} · pendiente {}. Elija otro método para completar (I: resumen e impresión).",
                    money(p.paid()),
                    money(p.due())
                )
            } else {
                format!(
                    "Abono registrado. Pagado {} · saldo {}. Elija otro método para completar (I: resumen e impresión).",
                    money(p.paid()),
                    money(p.due())
                )
            });
            return None;
        }
        if !paid_flag && !refund {
            if let Err(e) = api.set_to_paid(p.invoice_id) {
                p.error = Some(format!("No se pudo cerrar la factura como pagada: {e:#}. Enter reintenta."));
                p.stage = PayStage::Choose;
                return None;
            }
        }
        // An advance only becomes available credit when its deposit invoice is fully paid.
        if !refund && p.kind == 3 {
            if let Err(e) = api.mark_credit_available(p.invoice_id) {
                p.note = Some(format!("Anticipo cobrado; no quedó como crédito: {e:#}. Complete desde Dolibarr."));
            }
        }
        let reference = if p.reference.is_empty() { format!("#{}", p.invoice_id) } else { p.reference.clone() };
        let last = p.made.last().map(|m| m.1).unwrap_or(0.0);
        if p.from_sale {
            self.reset_sale();
        }
        Some(Done {
            invoice_id: p.invoice_id,
            reference,
            total: if refund { rd(p.total.abs()) } else { p.total },
            tendered: if is_cash { tendered } else { None },
            change: if is_cash { tendered.map(|t| rd((t - last).max(0.0))).unwrap_or(0.0) } else { 0.0 },
            method: match p.made.len() {
                0 => "Anticipos".to_string(),
                1 => mlabel,
                _ => "Varios métodos".to_string(),
            },
            refund,
            kind: p.kind,
            pending: None,
            note: None,
            print_msg: None,
            doc: None,
        })
    }

    /// Re-reads the invoice and updates `remain`. Returns the invoice's `paye` flag.
    fn refresh_payment(&mut self, api: &Api, p: &mut Payment) -> Result<bool> {
        let inv = api.get_invoice(p.invoice_id)?;
        p.remain = vf(&inv, "remaintopay");
        p.total = vf(&inv, "total_ttc");
        Ok(vi(&inv, "paye") == 1)
    }

    /// Validates the invoice without collecting anything and, when a term is chosen, sets it on the
    /// invoice (`cond_reglement_id`). The invoice is left pending so it can be paid later (Alt+F5) and
    /// the app goes to the done screen, which keeps the print option (P). On an invoice that is
    /// already validated only the term changes: nothing is validated again.
    /// Returns true when the payment screen is finished (it sets the screen itself).
    fn pay_without_payment(&mut self, p: &mut Payment) -> bool {
        let Some(api) = self.api() else { return false };
        self.drain = true;
        p.error = None;
        p.note = None;
        let term = p.terms.get(p.term_sel).cloned();
        let term_id = term.as_ref().map(|t| t.id).unwrap_or(0);
        if !p.validated {
            let wh = if self.tp.no_decrease_stock { 0 } else { self.cfg.default_warehouse_id.or(self.tp.warehouse).unwrap_or(0) };
            if let Err(e) = api.validate_invoice(p.invoice_id, wh) {
                p.error = Some(format!("No se pudo validar la factura: {e:#}"));
                return false;
            }
            p.validated = true;
            self.draft_id = None;
            p.reference = api.get_invoice(p.invoice_id).map(|v| vs(&v, "ref")).unwrap_or_default();
        }
        let mut when = String::new();
        if term_id > 0 {
            match api.set_payment_terms(p.invoice_id, term_id) {
                Ok(()) => {
                    p.term_id = term_id;
                    when = format!(" — condición: {}", term.as_ref().map(|t| t.text()).unwrap_or_default());
                    // The due date moves with the term: read it back so the screen and the lists agree.
                    if let Ok(v) = api.get_invoice(p.invoice_id) {
                        p.condition = invoice_terms(&v);
                        p.due_ts = invoice_due_ts(&v);
                    }
                }
                Err(e) => p.error = Some(format!("Factura validada, pero no se pudo fijar la condición de pago: {e:#}")),
            }
        }
        if let Err(e) = self.refresh_payment(&api, p) {
            p.error = Some(format!("Factura validada, pero no se pudo releer el saldo: {e:#}"));
        }
        if p.error.is_some() {
            return false;
        }
        // Same done screen as a payment, so the ticket can be printed (P) or saved (G).
        let pending = p.due();
        let reference = if p.reference.is_empty() { format!("#{}", p.invoice_id) } else { p.reference.clone() };
        let mut d = Done {
            invoice_id: p.invoice_id,
            reference,
            total: p.total,
            tendered: None,
            change: 0.0,
            method: format!("Sin cobro{when}"),
            refund: false,
            kind: p.kind,
            pending: Some(pending),
            note: None,
            print_msg: None,
            doc: None,
        };
        if p.from_sale {
            self.reset_sale();
        }
        if self.cfg.auto_print && self.backend {
            self.do_print(&mut d);
        }
        self.screen = Screen::Done(d);
        true
    }

    /// Applies `amount` of the picked credit to the invoice. A draft takes it as a negative line
    /// (`usediscount`); a validated invoice takes it as a payment (`usecreditnote`). When it is less
    /// than the whole credit, the credit is split first so the rest stays available.
    fn apply_discount(&mut self, p: &mut Payment, amount: f64) -> bool {
        let Some(api) = self.api() else { return false };
        self.drain = true;
        p.error = None;
        p.note = None;
        let Some(c) = p.disc_pick.clone() else { return false };
        let amount = rd(amount);
        // How the credit enters an invoice follows `advance_mode`, like Alt+F6:
        //   line    -> negative line of the draft (usediscount); the total drops
        //   payment -> payment of the validated invoice (usecreditnote); the balance drops
        // A validated invoice cannot take a line, so it always goes the payment way.
        let as_line = self.cfg.advance_mode == AdvanceMode::Line && !p.validated;
        let mut validated_now = false;
        if !as_line && !p.validated {
            let wh = if self.tp.no_decrease_stock { 0 } else { self.cfg.default_warehouse_id.or(self.tp.warehouse).unwrap_or(0) };
            if let Err(e) = api.validate_invoice(p.invoice_id, wh) {
                p.error = Some(format!("No se pudo validar la factura: {e:#}"));
                return false;
            }
            p.validated = true;
            validated_now = true;
            self.draft_id = None;
            p.reference = api.get_invoice(p.invoice_id).map(|v| vs(&v, "ref")).unwrap_or_default();
        }
        let mut discount_id = c.id;
        if amount + 0.005 < c.amount_ttc {
            // Split first: the backend returns the part to apply (`id`) and the rest (`remaining_id`).
            match api.split_discount(c.id, amount) {
                Ok(split) if (split.amount_ttc - amount).abs() < 0.01 => discount_id = split.id,
                Ok(split) => {
                    p.error = Some(format!("El servidor dividió el descuento en {} y no en {}", money(split.amount_ttc), money(amount)));
                    return false;
                }
                Err(e) => {
                    p.error = Some(format!("No se pudo dividir el descuento: {e:#}"));
                    return false;
                }
            }
        }
        let applied = if as_line { api.use_discount(p.invoice_id, discount_id) } else { api.use_credit_note(p.invoice_id, discount_id) };
        if let Err(e) = applied {
            p.error = Some(format!("Descuento NO aplicado: {e:#}. Enter reintenta."));
            return false;
        }
        if let Err(e) = self.refresh_payment(&api, p) {
            p.error = Some(format!("Descuento aplicado, pero no se pudo releer la factura: {e:#}"));
            return false;
        }
        p.credit = rd((p.credit - amount).max(0.0));
        p.disc_pick = None;
        p.disc_amount.clear();
        p.stage = PayStage::Choose;
        let how = if as_line { "línea negativa" } else if validated_now { "factura validada, aplicado como pago" } else { "aplicado como pago" };
        p.note = Some(format!("Descuento {}: {} · saldo {}", how, money(amount), money(p.due())));
        true
    }

    // ---------- done screen / printing ----------

    fn key_done(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Enter | KeyCode::Esc | KeyCode::F(12) => {
                self.screen = Screen::Sale;
                self.info("Nueva venta");
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                if let Screen::Done(mut d) = std::mem::replace(&mut self.screen, Screen::Sale) {
                    self.do_print(&mut d);
                    self.screen = Screen::Done(d);
                }
            }
            KeyCode::Char('g') | KeyCode::Char('G') => {
                let msg = match &self.screen {
                    Screen::Done(d) => save_doc(d),
                    _ => return,
                };
                if let Screen::Done(d) = &mut self.screen {
                    d.print_msg = Some(msg);
                }
            }
            KeyCode::Char('i') | KeyCode::Char('I') => {
                // The invoice just closed, as the summary: lines, payments and its print option.
                let id = match &self.screen {
                    Screen::Done(d) => d.invoice_id,
                    _ => return,
                };
                self.open_invoice_readonly(id);
            }
            _ => {}
        }
    }

    /// POST /takeposext/invoices/{id}/print: the backend sends the ticket to the terminal's
    /// preconfigured printer and returns the document as base64.
    pub(crate) fn do_print(&mut self, d: &mut Done) {
        let Some(api) = self.api.clone() else { return };
        self.drain = true;
        d.print_msg = Some(match api.print_invoice(d.invoice_id, &self.cfg.terminal) {
            Ok(Some(v)) => {
                if let Some(doc) = v.get("document") {
                    let b64 = vs(doc, "base64");
                    if !b64.is_empty() {
                        d.doc = Some((vs(doc, "filename"), b64));
                    }
                }
                Api::print_message(&v)
            }
            Ok(None) => "Módulo backend takeposext no instalado: no hay impresión".to_string(),
            Err(e) => format!("Error al imprimir: {e:#}"),
        });
    }
}

/// Writes the base64 document returned by the print endpoint to the current directory.
pub(crate) fn save_doc(d: &Done) -> String {
    use base64::Engine;
    let Some((name, b64)) = &d.doc else { return "No hay documento para guardar (pulse P primero)".to_string() };
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect();
    let safe = if safe.is_empty() { format!("{}.pdf", d.reference.replace(['(', ')'], "")) } else { safe };
    match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
        Ok(bytes) => match std::fs::write(&safe, bytes) {
            Ok(()) => format!("Guardado: {safe}"),
            Err(e) => format!("No se pudo guardar {safe}: {e}"),
        },
        Err(e) => format!("Base64 inválido: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// Tests that change the global decimals must not run in parallel.
    static LOCK: Mutex<()> = Mutex::new(());

    fn product(price_ht: f64, vat: f64, min: f64) -> Product {
        Product {
            id: 1,
            reference: "R".into(),
            label: "L".into(),
            price_ht,
            price_min_ht: min,
            vat,
            kind: 0,
            barcode: String::new(),
            description: String::new(),
            for_sale: true,
            stock: Some(3.0),
        }
    }

    #[test]
    fn due_badge_marks_overdue_invoices() {
        set_decimals(0);
        let day = 86_400;
        assert_eq!(due_badge(now_ts() - 3 * day), "VENCIDA 3d");
        assert_eq!(due_badge(now_ts()), "vence hoy");
        assert_eq!(due_badge(now_ts() + 2 * day), "en 2d");
        assert_eq!(due_badge(0), "", "sin fecha de vencimiento no hay insignia");
    }

    #[test]
    fn money_formats_with_configured_decimals() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_decimals(2);
        assert_eq!(money(1234567.5), "$1.234.567,50");
        assert_eq!(money(-10.0), "-$10,00");
        set_decimals(0);
        assert_eq!(money(1234567.5), "$1.234.568");
        assert_eq!(money(0.0), "$0");
        set_decimals(2);
    }

    #[test]
    fn amounts_parse_es_co_style() {
        assert_eq!(parse_amount("12.500"), Some(12500.0));
        assert_eq!(parse_amount("12.500,50"), Some(12500.5));
        assert_eq!(parse_amount("12500.5"), Some(12500.5));
        assert_eq!(parse_amount(""), None);
        assert_eq!(parse_qty("2,5"), Some(2.5));
        assert_eq!(parse_qty("0"), None);
    }

    #[test]
    fn monetary_discount_gives_exact_gross_minus_discount() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_decimals(0);
        let l = SaleLine { product: product(10000.0, 19.0, 0.0), qty: 2.0, discount_pct: 0.0, discount_amt: 3800.0, keep_separate: false };
        assert_eq!(l.gross_ttc().round(), 23800.0);
        assert_eq!(l.ttc(), 20000.0);
        assert!((l.eff_pct() - 15.966386554).abs() < 1e-6);
        let p = SaleLine { discount_pct: 10.0, discount_amt: 0.0, ..l.clone() };
        assert_eq!(p.ttc(), 21420.0);
        set_decimals(2);
    }

    #[test]
    fn credit_note_total_follows_selection_and_quantity() {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_decimals(0);
        let mk = |sel: bool, qty: f64| CnLine {
            line_id: 1,
            fk_product: 1,
            label: "x".into(),
            desc: String::new(),
            qty_max: 3.0,
            qty,
            selected: sel,
            subprice: 1000.0,
            vat: 19.0,
            remise: 0.0,
            kind: 0,
        };
        let d = CreditNoteDlg { invoice_id: 1, reference: "FA1".into(), socid: 1, lines: vec![mk(true, 2.0), mk(false, 3.0)], sel: 0, dest: NcDest::Total };
        assert_eq!(d.total(), 2380.0);
        set_decimals(2);
    }

    #[test]
    fn hourly_buckets_use_the_local_hour_and_skip_other_users() {
        use crate::flows::{hour_buckets, HEvent};
        use chrono::TimeZone;
        let at = |h: u32, m: u32| chrono::Local.with_ymd_and_hms(2026, 10, 25, h, m, 0).unwrap().timestamp();
        let ev = vec![
            HEvent { ts: at(18, 5), uid: 1, amount: 10000.0 },
            HEvent { ts: at(18, 55), uid: 2, amount: 4000.0 },
            HEvent { ts: at(19, 10), uid: 1, amount: -5000.0 },
        ];
        let (sums, counts) = hour_buckets(&ev, None);
        assert_eq!((sums[18], counts[18], sums[19], counts[19]), (14000.0, 2, -5000.0, 1));
        assert_eq!(sums[23], 0.0);
        let (sums, _) = hour_buckets(&ev, Some(2));
        assert_eq!((sums[18], sums[19]), (4000.0, 0.0));
    }

    #[test]
    fn terminal_conf_reads_backend_json() {
        let t = json!({
            "id": "1", "name": "Caja 1", "thirdparty_id": 12, "warehouse_id": "3",
            "no_decrease_stock": false,
            "bank_accounts": { "LIQ": 1, "CB": "3", "CHQ": 0 },
            "options": { "group_same_product": false, "qty_in_stock": true, "forbid_sales_to_default_customer": "1" }
        });
        let c = TerminalConf::from_json(&t);
        assert_eq!(c.thirdparty, Some(12));
        assert_eq!(c.warehouse, Some(3));
        assert!(!c.group_same && c.qty_in_stock && c.forbid_default_customer);
    }

    #[test]
    fn product_uses_multiprice_level_and_min_price() {
        let v = json!({"id":"5","ref":"A","label":"B","price":"100","tva_tx":"19","price_min":"90",
            "multiprices":{"1":"100","2":"80"},"multiprices_tva_tx":{"1":"19","2":"5"},"multiprices_min":{"2":"70"},"status":"1"});
        let p1 = Product::from_json(&v, 1).unwrap();
        assert_eq!((p1.price_ht, p1.vat), (100.0, 19.0));
        let p2 = Product::from_json(&v, 2).unwrap();
        assert_eq!((p2.price_ht, p2.vat, p2.price_min_ht), (80.0, 5.0, 70.0));
    }
}

#[cfg(test)]
mod e2e {
    //! Drives the real App (keyboard events, real HTTP) against a mock Dolibarr when TAKEPOS_MOCK is set.
    use super::*;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use crate::config::AdvanceMode;

    /// Fresh mock state for this test: the suite shares one mock server, so the credits and
    /// invoices one test spends must not leak into the next one.
    fn mock() -> Option<String> {
        let url = std::env::var("TAKEPOS_MOCK").ok()?;
        reqwest::blocking::Client::new().post(format!("{url}/__reset")).send().ok()?;
        Some(url)
    }

    fn key(app: &mut App, c: KeyCode) {
        app.on_key(KeyEvent::new(c, KeyModifiers::NONE));
    }
    /// Card, empty amount (= whole balance), confirm with S.
    fn pay_full(app: &mut App) {
        key(app, KeyCode::Down);
        key(app, KeyCode::Enter);
        key(app, KeyCode::Enter);
        key(app, KeyCode::Char('s'));
    }
    fn typ(app: &mut App, s: &str) {
        for ch in s.chars() {
            key(app, KeyCode::Char(ch));
        }
    }

    #[test]
    fn sale_with_monetary_discount_card_payment_and_print() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        assert_eq!(app.user.name, "Ana Lopez");
        assert!(!app.user.admin);
        assert!(app.backend);
        assert_eq!(app.customer.as_ref().map(|c| c.id), Some(5), "default customer comes from the terminal");

        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.lines.len(), 1);

        // Enter on the line: qty 2 + discount 3800 is below the minimum price -> refused
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Enter);
        for _ in 0..3 {
            key(&mut app, KeyCode::Backspace);
        }
        typ(&mut app, "2");
        key(&mut app, KeyCode::Tab);
        typ(&mut app, "3800");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.modal, Modal::Form(_)), "form stays open when below minimum price");
        assert!(app.status.as_ref().unwrap().0.contains("mínimo"), "{:?}", app.status);
        // fix it: 2000 (unit net 9159 >= 9000)
        for _ in 0..4 {
            key(&mut app, KeyCode::Backspace);
        }
        typ(&mut app, "2000");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.modal, Modal::None));
        assert_eq!(app.lines[0].qty, 2.0);
        assert_eq!(app.lines[0].discount_amt, 2000.0);
        assert_eq!(app.lines[0].ttc(), 21800.0);

        key(&mut app, KeyCode::Esc); // back to lookup
        key(&mut app, KeyCode::F(12));
        let Screen::Payment(p) = &app.screen else { panic!("expected payment screen, status {:?}", app.status) };
        assert_eq!(p.total, 21800.0, "server total after exact monetary discount");
        assert!(p.error.is_none(), "{:?}", p.error);
        // LIQ and CB come configured by the terminal; VIR (bank_account_id 0) must not be offered.
        assert_eq!(p.methods.len(), 2);
        assert_eq!(p.methods[0].label, "Cash/Caja");
        assert_eq!(p.methods[1].bank_id, 2, "card takes the account the terminal pairs with CB");

        pay_full(&mut app);
        let Screen::Done(d) = &app.screen else { panic!("expected done screen, status {:?}", app.status) };
        assert!(d.reference.starts_with("FA2610"), "{}", d.reference);
        assert_eq!(d.method, "Card/Banco", "el método muestra pago/cuenta");
        assert!(d.print_msg.as_deref().unwrap_or("").contains("EPSON"), "{:?}", d.print_msg);
        assert!(d.doc.is_some());
        assert!(app.lines.is_empty() && app.draft_id.is_none());
        // I: el resumen de la factura recién cobrada, imprimible, y Esc vuelve al recibo
        key(&mut app, KeyCode::Char('i'));
        {
            let Modal::Invoice(v) = &app.modal else { panic!("esperaba el resumen: {:?}", app.status) };
            assert!(v.paye && v.remain.abs() < 0.005, "pagada: {}", v.remain);
            assert!(v.readonly && v.lines.len() == 1, "{:?}", v.lines);
        }
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.screen, Screen::Done(_)), "Esc vuelve al recibo: {:?}", app.status);
    }

    #[test]
    fn advance_as_line_reduces_total_and_stock_is_checked() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        app.customer = Some(Customer { id: 7, name: "Cliente 7".into(), code: String::new(), tax_id: String::new(), remise_percent: 0.0, price_level: 1, credit: 0.0 });
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        // Alt+F6 -> apply advance
        app.on_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::ALT));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.credits.len(), 1, "{:?}", app.status);
        assert_eq!(app.credits_total(), 5000.0);
        key(&mut app, KeyCode::F(12));
        let Screen::Payment(p) = &app.screen else { panic!("expected payment, status {:?}", app.status) };
        assert_eq!(p.total, 6900.0, "11900 gross - 5000 advance applied as extra line");
        assert_eq!(p.due(), 6900.0);
    }

    fn sale_one_item(app: &mut App) {
        typ(app, "7701");
        key(app, KeyCode::Enter);
        key(app, KeyCode::F(12));
        pay_full(app);
        assert!(matches!(app.screen, Screen::Done(_)), "{:?}", app.status);
        key(app, KeyCode::Enter);
        assert!(matches!(app.screen, Screen::Sale));
    }

    #[test]
    fn credit_note_refund_and_credit_modes() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        sale_one_item(&mut app);

        // F3, empty source = recent invoices, pick the first, all lines selected by default
        key(&mut app, KeyCode::F(3));
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.modal, Modal::Drafts { kind: DraftKind::CreditSource, .. }), "{:?}", app.status);
        key(&mut app, KeyCode::Enter);
        let Modal::CreditNote(d) = &app.modal else { panic!("expected credit note dialog: {:?}", app.status) };
        assert_eq!(d.lines.len(), 1);
        assert!(d.lines[0].selected);
        assert_eq!(d.total(), 11900.0);
        assert!(d.dest == NcDest::Total, "el destino por defecto es total");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.modal, Modal::None));
        let msg = app.status.clone().unwrap().0;
        assert!(msg.contains("Nota crédito") && msg.contains("reembolsado"), "{msg}");

        // second credit note: partial refund, the same cycle as a standard invoice
        key(&mut app, KeyCode::F(3));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('p'));
        let Screen::Payment(p) = &app.screen else { panic!("parcial abre la pantalla de pago: {:?}", app.status) };
        assert!(p.refund, "la pantalla es de reembolso");
        assert_eq!(p.due(), 11900.0);
        key(&mut app, KeyCode::Enter); // elige método -> monto
        typ(&mut app, "5000");
        key(&mut app, KeyCode::Enter);
        let Screen::Payment(p) = &app.screen else { panic!("sigue en la pantalla de reembolso: {:?}", app.status) };
        assert_eq!(p.made.len(), 1, "{:?}", p.error);
        assert_eq!(p.due(), 6900.0, "reembolso parcial de la nota crédito");
        assert!(p.note.as_deref().unwrap_or("").contains("I: resumen e impresión"), "{:?}", p.note);
        // I: resumen de la nota crédito (tipo 2) y su opción de imprimir, también en el reembolso
        key(&mut app, KeyCode::Char('i'));
        {
            let Modal::Invoice(v) = &app.modal else { panic!("esperaba el resumen de la NC: {:?}", app.status) };
            assert_eq!(v.kind, 2, "es una nota crédito");
            assert!(v.readonly && v.remain < -0.005, "pendiente de reembolsar: {}", v.remain);
        }
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.screen, Screen::Payment(_)), "Esc vuelve al reembolso: {:?}", app.status);
        // the rest, like any invoice: empty amount = the whole balance
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('s'));
        let Screen::Done(d) = &app.screen else { panic!("reembolso completo: {:?}", app.status) };
        assert!(d.refund && d.total == 11900.0, "{} {}", d.refund, d.total);
    }

    #[test]
    fn payment_validates_without_collection_and_applies_a_partial_credit() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, advance_mode: AdvanceMode::Payment, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");

        // V: validate without collecting, with a 30-day term
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert_eq!(p.due(), 11900.0);
            assert_eq!(p.credit, 100000.0, "absolute_creditnote del tercero");
        }
        key(&mut app, KeyCode::Char('v'));
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            // El borrador ya trae la condición del tercero: se salta la lista y solo confirma.
            assert!(matches!(p.stage, PayStage::NoPayConfirm), "{:?}", p.stage);
            assert_eq!(p.terms.len(), 3, "sin condición + las dos del diccionario");
            assert_eq!(p.terms[p.term_sel].id, 1, "preseleccionada la condición de la factura");
        }
        key(&mut app, KeyCode::Esc); // Esc desde la confirmación: cambiar la condición
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::NoPayTerms));
            assert_eq!(p.term_sel, 1, "la condición de la factura sigue marcada");
        }
        key(&mut app, KeyCode::Down); // 30D
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::NoPayConfirm));
        }
        key(&mut app, KeyCode::Char('s'));
        {
            // El diálogo de la validación sin pago trae la opción de imprimir (P / G).
            let Screen::Done(d) = &app.screen else { panic!("{:?}", app.status) };
            assert_eq!(d.pending, Some(11900.0), "queda pendiente de pago");
            assert!(d.method.contains("30 jours"), "la condición elegida: {}", d.method);
        }
        key(&mut app, KeyCode::Enter); // nueva venta
        assert!(matches!(app.screen, Screen::Sale), "{:?}", app.status);

        // D: apply 10000 of the 100000 credit (split first, the rest stays available)
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        key(&mut app, KeyCode::Char('d'));
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::DiscountPick));
            assert_eq!(p.discounts.len(), 2);
            assert_eq!(p.discounts[1].amount_ttc, 100000.0);
        }
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::DiscountAmount));
            assert_eq!(p.disc_amount, "11900.00", "se precarga el menor entre el crédito y el saldo");
        }
        for _ in 0.."11900.00".len() {
            key(&mut app, KeyCode::Backspace);
        }
        // more than the sale (20000) and more than the credit (200000): both refused
        typ(&mut app, "20000");
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(p.error.as_deref().unwrap_or("").contains("No puede superar"), "{:?}", p.error);
            assert!(matches!(p.stage, PayStage::DiscountAmount), "no deja aumentar");
        }
        for _ in 0.."20000".len() {
            key(&mut app, KeyCode::Backspace);
        }
        typ(&mut app, "10000");
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::Choose), "{:?} {:?}", p.stage, p.error);
            assert!(p.validated, "la factura se valida antes de aplicar el crédito");
            assert_eq!(p.total, 11900.0, "el crédito entra como pago, no como línea");
            assert_eq!(p.paid(), 10000.0);
            assert_eq!(p.due(), 1900.0);
            assert_eq!(p.credit, 90000.0, "el resto del crédito sigue disponible");
            assert!(p.note.as_deref().unwrap_or("").contains("como pago"), "{:?}", p.note);
        }

        // leave the pending invoice (Esc to the confirm, whichever stage, then S)
        for _ in 0..3 {
            key(&mut app, KeyCode::Esc);
        }
        key(&mut app, KeyCode::Char('s'));
        assert!(matches!(app.screen, Screen::Sale), "{:?}", app.status);

        // advance_mode = line: the same credit enters as a negative line of the draft, no validation
        app.cfg.advance_mode = AdvanceMode::Line;
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        key(&mut app, KeyCode::Char('d'));
        key(&mut app, KeyCode::Down); // the 90000 that is left after the split
        key(&mut app, KeyCode::Enter);
        for _ in 0.."11900.00".len() {
            key(&mut app, KeyCode::Backspace);
        }
        typ(&mut app, "10000");
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::Choose), "{:?} {:?}", p.stage, p.error);
            assert!(!p.validated, "en modo línea no hace falta validar para aplicar");
            assert_eq!(p.total, 1900.0, "el crédito entra como línea negativa");
            assert_eq!(p.due(), 1900.0);
            assert!(p.note.as_deref().unwrap_or("").contains("línea negativa"), "{:?}", p.note);
        }
    }

    #[test]
    fn an_open_invoice_is_not_validated_again_and_only_changes_the_term() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url.clone(), decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");

        // Una venta validada sin cobrar: queda pendiente con su condición de pago
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        key(&mut app, KeyCode::Char('v'));
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::NoPayConfirm), "{:?}", p.stage);
        }
        key(&mut app, KeyCode::Char('s'));
        assert!(matches!(app.screen, Screen::Done(_)), "{:?}", app.status);
        key(&mut app, KeyCode::Enter);

        // Alt+F5: la factura ya validada se abre en la pantalla de cobro
        app.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::ALT));
        assert!(matches!(app.modal, Modal::Drafts { kind: DraftKind::Pending, .. }), "{:?}", app.status);
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(p.validated, "ya está validada y empezada a pagar");
            assert_eq!(p.term_id, 1, "condición que trae la factura");
            assert_eq!(p.condition, "Due Upon Receipt");
        }
        // V ya no valida: solo ofrece cambiar la condición (no aparece "validar sin pago")
        key(&mut app, KeyCode::Char('v'));
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(matches!(p.stage, PayStage::NoPayTerms), "aquí la lista es para cambiarla");
            assert_eq!(p.term_sel, 1, "marcada la que ya tiene");
        }
        key(&mut app, KeyCode::Down); // 30 jours
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('s'));
        {
            let Screen::Done(d) = &app.screen else { panic!("{:?}", app.status) };
            assert_eq!(d.pending, Some(11900.0), "sigue pendiente: no se cobró nada");
            assert!(d.method.contains("30 jours"), "{}", d.method);
        }

        // Un solo validate en todo el ciclo: la segunda vez no se vuelve a validar
        let log = reqwest::blocking::Client::new()
            .get(format!("{url}/__log"))
            .header("DOLAPIKEY", "tok")
            .send()
            .and_then(|r| r.text())
            .unwrap_or_default();
        assert_eq!(log.matches("/validate").count(), 1, "{log}");
        assert!(log.contains("/paymentterms"), "se fijó la condición: {log}");
    }

    #[test]
    fn advances_accept_the_terminals_default_thirdparty() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        // the terminal brings a thirdparty: it is a valid owner for an advance
        let default_id = app.customer.as_ref().expect("tercero por defecto").id;
        assert_eq!(Some(default_id), app.default_customer.as_ref().map(|c| c.id));
        app.on_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::ALT));
        assert!(matches!(app.modal, Modal::AdvanceMenu(_)), "{:?}", app.status);
        key(&mut app, KeyCode::Char('1')); // 1 = aplicar anticipos/créditos disponibles
        assert!(matches!(app.modal, Modal::Credits { .. }), "{:?}", app.status);
        assert!(!app.status.clone().map(|s| s.0.contains("Seleccione un cliente")).unwrap_or(false), "{:?}", app.status);
    }

    #[test]
    fn advance_with_an_initial_installment_waits_for_the_balance() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url.clone(), decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        assert_eq!(app.customer.as_ref().map(|c| c.id), Some(5), "cliente por defecto del terminal");

        // Alt+F6 → 2 (nuevo anticipo): 4000 ahora de un total de 10000
        app.on_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::ALT));
        key(&mut app, KeyCode::Char('2'));
        let Modal::Form(f) = &app.modal else { panic!("esperaba el formulario: {:?}", app.status) };
        assert_eq!(f.labels.len(), 3);
        assert!(f.labels[0].contains("cuota inicial") && f.labels[1].contains("Total"), "{:?}", f.labels);
        typ(&mut app, "4000");
        key(&mut app, KeyCode::Tab);
        typ(&mut app, "10000");
        key(&mut app, KeyCode::Enter); // pasa a Concepto
        key(&mut app, KeyCode::Enter); // envía → condiciones de pago del anticipo
        {
            let Modal::AdvanceTerms { items, sel, total, initial, .. } = &app.modal else { panic!("esperaba las condiciones: {:?}", app.status) };
            assert_eq!(*total, 10_000.0);
            assert_eq!(*initial, 4_000.0);
            assert_eq!(items[*sel].id, 1, "contado preseleccionado, como antes");
        }
        key(&mut app, KeyCode::Esc); // vuelve al formulario con los valores intactos
        {
            let Modal::Form(f) = &app.modal else { panic!("Esc vuelve al formulario: {:?}", app.status) };
            assert_eq!(f.values[0], "4000");
            assert_eq!(f.values[1], "10000");
        }
        key(&mut app, KeyCode::Enter); // envía otra vez
        key(&mut app, KeyCode::Down); // 30 jours
        key(&mut app, KeyCode::Enter); // crea el anticipo con esa condición
        let Screen::Done(d) = &app.screen else { panic!("el anticipo deja su recibo: {:?}", app.status) };
        assert_eq!(d.kind, 3, "es la factura de anticipo");
        assert_eq!(d.total, 10_000.0);
        assert_eq!(d.pending, Some(6_000.0), "solo se cobró la cuota inicial");
        assert_eq!(d.method, "Cash/Caja");
        let note = d.note.clone().unwrap_or_default();
        assert!(
            note.contains(&format!("Recibido {}", money(4_000.0))) && note.contains("condición: 30 jours") && note.contains("a crédito"),
            "{note}"
        );
        assert!(app.credits.is_empty(), "el anticipo no es crédito hasta completar el saldo");
        // I desde el recibo: resumen e impresión del anticipo recién creado
        key(&mut app, KeyCode::Char('i'));
        {
            let Modal::Invoice(v) = &app.modal else { panic!("esperaba el resumen del anticipo: {:?}", app.status) };
            assert!(v.kind == 3 && v.readonly && v.remain == 6_000.0, "{:?}", v.kind);
        }
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.screen, Screen::Done(_)), "Esc vuelve al recibo: {:?}", app.status);
        key(&mut app, KeyCode::Enter); // nueva venta
        assert!(matches!(app.screen, Screen::Sale), "{:?}", app.status);

        // Alt+F5: el anticipo aparece pendiente; se cobra el saldo y entonces queda a crédito
        app.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::ALT));
        assert!(matches!(app.modal, Modal::Drafts { kind: DraftKind::Pending, .. }), "{:?}", app.status);
        key(&mut app, KeyCode::Enter);
        let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
        assert_eq!(p.kind, 3, "es la factura de anticipo");
        assert_eq!(p.due(), 6000.0, "solo la cuota pendiente");
        // I: resumen del anticipo y su opción de imprimir, antes de cobrar el saldo
        key(&mut app, KeyCode::Char('i'));
        {
            let Modal::Invoice(v) = &app.modal else { panic!("esperaba el resumen del anticipo: {:?}", app.status) };
            assert_eq!(v.kind, 3, "anticipo");
            assert!(v.readonly, "no se reabre el ciclo desde el cobro");
            assert_eq!(v.remain, 6000.0, "el saldo que se va a cobrar");
        }
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.screen, Screen::Payment(_)), "Esc vuelve al cobro: {:?}", app.status);
        pay_full(&mut app);
        assert!(matches!(app.screen, Screen::Done(_)), "{:?}", app.status);
        let log = reqwest::blocking::Client::new()
            .get(format!("{url}/__log"))
            .header("DOLAPIKEY", "tok")
            .send()
            .and_then(|r| r.text())
            .unwrap_or_default();
        assert!(log.contains("markAsCreditAvailable"), "el anticipo completo queda a crédito: {log}");
    }

    #[test]
    fn advance_as_payment_is_consumed_after_validation() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, advance_mode: AdvanceMode::Payment, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        app.customer = Some(Customer { id: 7, name: "Cliente 7".into(), code: String::new(), tax_id: String::new(), remise_percent: 0.0, price_level: 1, credit: 0.0 });
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        app.on_key(KeyEvent::new(KeyCode::F(6), KeyModifiers::ALT));
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
        assert_eq!(p.total, 11900.0, "invoice keeps the full total; the advance is paid later");
        assert_eq!(p.due(), 6900.0);
        pay_full(&mut app);
        let Screen::Done(d) = &app.screen else { panic!("{:?}", app.status) };
        assert!(d.reference.starts_with("FA2610"));
        assert!(app.credits.is_empty());
    }

    #[test]
    fn password_login_gets_a_token_and_wrong_password_is_rejected() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        let err = app.login_with_password("ana", "bad").unwrap_err();
        assert!(format!("{err:#}").contains("incorrectos"), "{err:#}");
        assert!(app.api.is_none());
        // typed through the login screen: user, Enter, password, Enter
        app.screen = Screen::Login(LoginForm::new());
        typ(&mut app, "ana");
        key(&mut app, KeyCode::Enter);
        typ(&mut app, "secret");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.screen, Screen::Sale), "{:?}", app.screen_label());
        assert_eq!(app.user.name, "Ana Lopez");
    }

    #[test]
    fn settings_server_test_works_with_and_without_a_session() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        // no session: the mock answers 401 (token not provided) -> reachable, not an error
        app.screen = Screen::Settings(SettingsForm::from_config(&app.cfg, true));
        app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        let Screen::Settings(f) = &app.screen else { panic!() };
        let (m, err) = f.msg.clone().unwrap();
        assert!(!err && m.contains("alcanzable"), "{m}");
        // with a session: real /status plus backend detection
        app.start_session("tok").expect("session");
        app.screen = Screen::Settings(SettingsForm::from_config(&app.cfg, false));
        app.on_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
        let Screen::Settings(f) = &app.screen else { panic!() };
        let (m, err) = f.msg.clone().unwrap();
        assert!(!err && m.contains("takeposext instalado"), "{m}");
    }

    #[test]
    fn partial_payments_stack_then_a_pending_invoice_is_paid_with_cash_change() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        key(&mut app, KeyCode::Down); // card
        key(&mut app, KeyCode::Enter);
        // a card cannot pay more than the balance
        typ(&mut app, "20000");
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(p.error.as_deref().unwrap_or("").contains("excede"), "{:?}", p.error);
            assert!(!p.validated, "nothing was sent to the server yet");
        }
        for _ in 0..5 {
            key(&mut app, KeyCode::Backspace);
        }
        typ(&mut app, "5000");
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(p.validated);
            assert_eq!(p.due(), 6900.0);
            assert_eq!(p.paid(), 5000.0);
            assert_eq!(p.made.len(), 1);
            assert!(matches!(p.stage, PayStage::Choose));
        }
        // leave with the balance pending (confirmation), the sale in progress is cleared
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('s'));
        assert!(matches!(app.screen, Screen::Sale));
        assert!(app.lines.is_empty());
        assert!(app.status.as_ref().unwrap().0.contains("pendiente"), "{:?}", app.status);

        // Alt+F5: pending invoices -> pay the rest with cash, 10000 received -> change 3100
        app.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::ALT));
        assert!(matches!(app.modal, Modal::Drafts { kind: DraftKind::Pending, .. }), "{:?}", app.status);
        key(&mut app, KeyCode::Enter);
        {
            let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
            assert!(!p.from_sale && p.validated);
            assert_eq!(p.due(), 6900.0);
        }
        key(&mut app, KeyCode::Up); // cash
        key(&mut app, KeyCode::Enter);
        typ(&mut app, "10000");
        key(&mut app, KeyCode::Enter);
        let Screen::Done(d) = &app.screen else { panic!("{:?}", app.status) };
        assert_eq!(d.tendered, Some(10000.0));
        assert_eq!(d.change, 3100.0);
        assert_eq!(d.method, "Cash/Caja");
        // paid invoices no longer show up as pending
        key(&mut app, KeyCode::Enter);
        app.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::ALT));
        assert!(matches!(app.modal, Modal::None), "{:?}", app.status);
        assert!(app.status.as_ref().unwrap().0.contains("No hay facturas pendientes"));
    }

    #[test]
    fn two_partial_payments_in_one_screen_complete_the_invoice() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        key(&mut app, KeyCode::Down); // card: 4000
        key(&mut app, KeyCode::Enter);
        typ(&mut app, "4000");
        key(&mut app, KeyCode::Enter);
        // I: resumen de la factura en cobro, con su opción de imprimir; Esc vuelve al cobro intacto
        key(&mut app, KeyCode::Char('i'));
        {
            let Modal::Invoice(v) = &app.modal else { panic!("esperaba el resumen: {:?}", app.status) };
            assert!(v.readonly, "desde el cobro no se reabre el ciclo de la factura");
            assert!(!v.lines.is_empty() && v.payments.len() == 1, "líneas y el abono de esta pantalla");
            assert_eq!(v.remain, 7900.0);
        }
        key(&mut app, KeyCode::Char('p')); // bloqueado: la factura se sigue cobrando aquí
        assert!(app.status.clone().map(|s| s.0.contains("Está en el cobro")).unwrap_or(false), "{:?}", app.status);
        key(&mut app, KeyCode::Esc);
        {
            let Screen::Payment(p) = &app.screen else { panic!("Esc vuelve al cobro: {:?}", app.status) };
            assert_eq!(p.made.len(), 1, "el abono sigue ahí");
            assert_eq!(p.due(), 7900.0);
        }
        key(&mut app, KeyCode::Enter); // same method again (Choose -> Amount), then the rest with empty amount
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('s'));
        let Screen::Done(d) = &app.screen else { panic!("{:?}", app.status) };
        assert_eq!(d.method, "Varios métodos");
        assert_eq!(d.total, 11900.0);
    }

    #[test]
    fn search_an_invoice_by_reference_open_it_and_pay_the_balance() {
        let Some(url) = mock() else { return };
        let mut app = App::new();
        app.cfg = Config { base_url: url, decimals: 0, ..Config::default() };
        set_decimals(0);
        app.start_session("tok").expect("login");
        // a validated invoice with a 5000 partial payment, left pending
        typ(&mut app, "7701");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::F(12));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        typ(&mut app, "5000");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Char('s'));
        assert!(matches!(app.screen, Screen::Sale));

        // F7, search by reference prefix; the newest match is first in the list
        key(&mut app, KeyCode::F(7));
        assert!(matches!(app.modal, Modal::Form(_)));
        typ(&mut app, "FA2610");
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.modal, Modal::Drafts { kind: DraftKind::Search, .. }) || matches!(app.modal, Modal::Invoice(_)), "{:?}", app.status);
        if matches!(app.modal, Modal::Drafts { .. }) {
            key(&mut app, KeyCode::Enter);
        }
        {
            let Modal::Invoice(v) = &app.modal else { panic!("expected the invoice view: {:?}", app.status) };
            assert_eq!(v.total, 11900.0);
            assert_eq!(v.remain, 6900.0);
            assert_eq!(v.paid, 5000.0);
            assert_eq!(v.payments.len(), 1);
            assert!(!v.paye && v.status >= 1);
        }
        // P goes to the payment screen of that invoice
        key(&mut app, KeyCode::Char('p'));
        let Screen::Payment(p) = &app.screen else { panic!("{:?}", app.status) };
        assert!(!p.from_sale && p.validated);
        assert_eq!(p.due(), 6900.0);
    }
}
