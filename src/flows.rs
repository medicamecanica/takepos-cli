//! Credit notes, advances (anticipos), cash control and the two report screens.

use crate::api::*;
use crate::app::*;
use anyhow::{anyhow, Result};
use chrono::{Local, NaiveDateTime, TimeZone};
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use serde_json::{json, Value};

// ---------- report state ----------

pub struct ReportState {
    pub from: i64,
    pub to: i64,
    /// Users who invoiced in the range (id, name). Radio index 0 = everyone.
    pub users: Vec<(i64, String)>,
    pub sel: usize,
    pub data: Option<Value>,
    pub cash: Option<Value>,
    pub msg: Option<String>,
}

/// One payment or invoice moment, bucketed by hour in the CLIENT's timezone (the server timezone
/// must never shift the bars).
#[derive(Clone, Copy)]
pub struct HEvent {
    pub ts: i64,
    pub uid: i64,
    /// Payments: signed (refunds negative). Invoices: total (credit notes negative).
    pub amount: f64,
}

pub struct HourlyState {
    pub from: i64,
    pub to: i64,
    pub users: Vec<(i64, String)>,
    pub sel: usize,
    pub payments: Vec<HEvent>,
    pub invoices: Vec<HEvent>,
    /// true = chart of payments (cash flow), false = chart of invoiced amounts.
    pub show_payments: bool,
    pub msg: Option<String>,
    pub truncated: bool,
}

/// Sum and count per local hour of day for the events of one user (None = everyone).
pub fn hour_buckets(events: &[HEvent], uid: Option<i64>) -> ([f64; 24], [u32; 24]) {
    use chrono::Timelike;
    let mut sums = [0.0; 24];
    let mut counts = [0u32; 24];
    for e in events.iter().filter(|e| uid.map(|u| u == e.uid).unwrap_or(true)) {
        if let Some(d) = Local.timestamp_opt(e.ts, 0).single() {
            let h = d.hour() as usize;
            sums[h] += e.amount;
            counts[h] += 1;
        }
    }
    (sums, counts)
}

pub fn fmt_ts(ts: i64) -> String {
    Local.timestamp_opt(ts, 0).single().map(|d| d.format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default()
}

fn date_of(ts: i64) -> String {
    Local.timestamp_opt(ts, 0).single().map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default()
}

fn parse_dt(s: &str) -> Option<i64> {
    let n = NaiveDateTime::parse_from_str(s.trim(), "%Y-%m-%d %H:%M").ok()?;
    Local.from_local_datetime(&n).earliest().map(|d| d.timestamp())
}

fn today_range() -> (i64, i64) {
    let s = day_start_ts();
    (s, s + 86_399)
}

fn parse_users(v: &Value) -> Vec<(i64, String)> {
    v.get("users").and_then(|u| u.as_array()).map(|a| a.iter().map(|u| (vi(u, "id"), vs(u, "name"))).collect()).unwrap_or_default()
}

fn cash_wh(app: &App) -> i64 {
    if app.tp.no_decrease_stock {
        0
    } else {
        app.cfg.default_warehouse_id.or(app.tp.warehouse).unwrap_or(0)
    }
}

impl App {
    // ---------- cash control ----------

    /// Suggests creating today's cash control when none exists for this terminal.
    pub(crate) fn check_cash_control(&mut self) {
        let Some(api) = self.api.clone() else { return };
        let today = date_of(day_start_ts());
        if let Ok(Some(v)) = api.cash_status(&self.cfg.terminal, &today) {
            let exists = v.get("exists").and_then(|x| x.as_bool()).unwrap_or(true);
            if !exists {
                self.modal = Modal::Confirm(ConfirmKind::OpenCash);
            }
        }
    }

    pub(crate) fn submit_form(&mut self, f: Form) -> Option<Modal> {
        match f.kind {
            FormKind::Line => self.submit_line_form(f),
            FormKind::CashOpen => {
                let Some(amount) = parse_amount(&f.values[0]).filter(|v| *v >= 0.0) else {
                    self.warn("Monto de apertura inválido");
                    return Some(Modal::Form(f));
                };
                let Some(api) = self.api() else { return None };
                self.drain = true;
                match api.cash_open(&self.cfg.terminal, &date_of(day_start_ts()), amount) {
                    Ok(Some(_)) => {
                        self.info(format!("Control de caja abierto con {}", money(amount)));
                        self.refresh_if_report();
                        None
                    }
                    Ok(None) => {
                        self.warn("Módulo backend takeposext no instalado");
                        None
                    }
                    Err(e) => {
                        self.err(e);
                        Some(Modal::Form(f))
                    }
                }
            }
            FormKind::CashClose => {
                let amt = |i: usize| if f.values[i].trim().is_empty() { Some(0.0) } else { parse_amount(&f.values[i]) };
                let (Some(cash), Some(cheque), Some(card)) = (amt(0), amt(1), amt(2)) else {
                    self.warn("Montos inválidos");
                    return Some(Modal::Form(f));
                };
                let Some(api) = self.api() else { return None };
                self.drain = true;
                match api.cash_close(f.aux, cash, cheque, card) {
                    Ok(Some(_)) => {
                        self.info("Caja cerrada");
                        self.refresh_if_report();
                        None
                    }
                    Ok(None) => {
                        self.warn("Control de caja no encontrado");
                        None
                    }
                    Err(e) => {
                        self.err(e);
                        Some(Modal::Form(f))
                    }
                }
            }
            FormKind::NewAdvance => {
                let (total, initial, concept) = match Self::advance_form(&f) {
                    Ok(x) => x,
                    Err(e) => {
                        self.warn(format!("{e:#}"));
                        return Some(Modal::Form(f));
                    }
                };
                let Some(api) = self.api() else { return None };
                self.drain = true;
                // The deposit invoice takes the term of the cashier, like any other sale: the
                // dictionary is shown first and the invoice is created with the chosen one.
                match api.payment_terms() {
                    Ok(list) => {
                        let items = Self::term_list(list);
                        // A deposit is normally immediate: preselect "contado" (id 1) like before.
                        let sel = items.iter().position(|t| t.id == 1).unwrap_or(0);
                        self.modal = Modal::AdvanceTerms { form: Box::new(f), items, sel, total, initial, concept };
                    }
                    Err(e) => {
                        self.err(e);
                        return Some(Modal::Form(f));
                    }
                }
                None
            }
            FormKind::CreditSource => {
                let txt = f.values[0].trim().to_string();
                let Some(api) = self.api() else { return None };
                self.drain = true;
                if txt.is_empty() {
                    match api.list_recent(15, &self.cfg.terminal) {
                        Ok(v) if !v.is_empty() => {
                            let items = v.iter().map(|i| Draft { id: vi(i, "id"), reference: vs(i, "ref"), customer_id: vi(i, "socid"), total: vf(i, "total_ttc"), due_ts: invoice_due_ts(i) }).collect();
                            self.modal = Modal::Drafts { items, sel: 0, kind: DraftKind::CreditSource };
                        }
                        Ok(_) => self.warn("No hay facturas recientes de este terminal"),
                        Err(e) => self.err(e),
                    }
                    return None;
                }
                match api.invoice_by_ref(&txt) {
                    Ok(Some(v)) => self.start_credit_note(vi(&v, "id")),
                    Ok(None) => match txt.parse::<i64>() {
                        Ok(id) => self.start_credit_note(id),
                        Err(_) => self.warn(format!("Factura «{txt}» no encontrada")),
                    },
                    Err(e) => self.err(e),
                }
                None
            }
            FormKind::InvoiceSearch => self.submit_invoice_search(f),
            FormKind::ReportRange => {
                let (Some(from), Some(to)) = (parse_dt(&f.values[0]), parse_dt(&f.values[1])) else {
                    self.warn("Formato: AAAA-MM-DD HH:MM");
                    return Some(Modal::Form(f));
                };
                if to < from {
                    self.warn("El rango es inválido (hasta < desde)");
                    return Some(Modal::Form(f));
                }
                match &mut self.screen {
                    Screen::Report(s) => {
                        s.from = from;
                        s.to = to + 59;
                    }
                    Screen::Hourly(s) => {
                        s.from = from;
                        s.to = to + 59;
                    }
                    _ => {}
                }
                self.refresh_if_report();
                None
            }
        }
    }

    fn refresh_if_report(&mut self) {
        match self.screen {
            Screen::Report(_) => self.refresh_report(),
            Screen::Hourly(_) => self.refresh_hourly(),
            _ => {}
        }
    }

    // ---------- closing report (F9) ----------

    pub(crate) fn open_report(&mut self) {
        if !self.backend {
            return self.warn("Requiere el módulo backend takeposext");
        }
        if !matches!(self.screen, Screen::Sale) {
            return;
        }
        let (from, to) = today_range();
        self.screen = Screen::Report(ReportState { from, to, users: vec![], sel: 0, data: None, cash: None, msg: None });
        self.refresh_report();
    }

    fn refresh_report(&mut self) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let mut st = match std::mem::replace(&mut self.screen, Screen::Sale) {
            Screen::Report(s) => s,
            other => {
                self.screen = other;
                return;
            }
        };
        let uid = if st.sel > 0 { st.users.get(st.sel - 1).map(|u| u.0) } else { None };
        match api.cash_report("/takeposext/cashreport", st.from, st.to, &self.cfg.terminal, uid) {
            Ok(Some(v)) => {
                let users = parse_users(&v);
                st.sel = uid.and_then(|id| users.iter().position(|u| u.0 == id)).map(|i| i + 1).unwrap_or(0);
                st.users = users;
                st.data = Some(v);
                st.msg = None;
            }
            Ok(None) => st.msg = Some("Endpoint /takeposext/cashreport no encontrado".into()),
            Err(e) => st.msg = Some(format!("{e:#}")),
        }
        st.cash = api.cash_status(&self.cfg.terminal, &date_of(st.from)).ok().flatten();
        self.screen = Screen::Report(st);
    }

    pub(crate) fn key_report(&mut self, k: KeyEvent) {
        let (n_users, from, to, cash) = match &self.screen {
            Screen::Report(s) => (s.users.len(), s.from, s.to, s.cash.clone()),
            _ => return,
        };
        match k.code {
            KeyCode::Esc => self.screen = Screen::Sale,
            KeyCode::Left | KeyCode::Right => {
                if let Screen::Report(s) = &mut self.screen {
                    let n = n_users + 1;
                    s.sel = if k.code == KeyCode::Right { (s.sel + 1) % n } else { (s.sel + n - 1) % n };
                }
                self.refresh_report();
            }
            KeyCode::Char('u') | KeyCode::Char('U') => self.refresh_report(),
            KeyCode::Char('r') | KeyCode::Char('R') => {
                self.modal = Modal::Form(Form::new(
                    FormKind::ReportRange,
                    "Rango del reporte",
                    "Formato AAAA-MM-DD HH:MM (hora local)",
                    &[("Desde", fmt_ts(from), false), ("Hasta", fmt_ts(to), false)],
                ));
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                let exists = cash.as_ref().and_then(|c| c.get("exists")).and_then(|x| x.as_bool()).unwrap_or(true);
                if exists {
                    self.warn("Ya existe un control de caja para ese día");
                } else {
                    self.modal = Modal::Confirm(ConfirmKind::OpenCash);
                }
            }
            KeyCode::Char('c') | KeyCode::Char('C') => {
                let id = cash.as_ref().map(|c| vi(c, "id")).unwrap_or(0);
                let status = cash.as_ref().map(|c| vi(c, "status")).unwrap_or(-1);
                if id == 0 || status != 0 {
                    self.warn("No hay un control de caja abierto para cerrar");
                } else {
                    let mut f = Form::new(
                        FormKind::CashClose,
                        "Cierre de caja: valores contados",
                        "Cuente el dinero; los esperados están en el reporte",
                        &[("Efectivo contado", String::new(), true), ("Cheques", String::new(), true), ("Tarjeta / otros", String::new(), true)],
                    );
                    f.aux = id;
                    self.modal = Modal::Form(f);
                }
            }
            _ => {}
        }
    }

    // ---------- hourly chart (F8) ----------

    pub(crate) fn open_hourly(&mut self) {
        if !self.backend {
            return self.warn("Requiere el módulo backend takeposext");
        }
        if !matches!(self.screen, Screen::Sale) {
            return;
        }
        let (from, to) = today_range();
        self.screen = Screen::Hourly(HourlyState { from, to, users: vec![], sel: usize::MAX, payments: vec![], invoices: vec![], show_payments: true, msg: None, truncated: false });
        self.refresh_hourly();
    }

    fn refresh_hourly(&mut self) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let me = self.user.id;
        let mut st = match std::mem::replace(&mut self.screen, Screen::Sale) {
            Screen::Hourly(s) => s,
            other => {
                self.screen = other;
                return;
            }
        };
        // Keep the selected user across refreshes; first load defaults to the current user.
        let keep = if st.sel == usize::MAX { Some(me) } else if st.sel > 0 { st.users.get(st.sel - 1).map(|u| u.0) } else { None };
        match api.cash_report("/takeposext/cashhourly", st.from, st.to, &self.cfg.terminal, None) {
            Ok(Some(v)) => {
                let users = parse_users(&v);
                st.sel = keep.and_then(|id| users.iter().position(|u| u.0 == id)).map(|i| i + 1).unwrap_or(0);
                st.users = users;
                let events = |key: &str, amount_key: &str, skip_deposits: bool| -> Vec<HEvent> {
                    v.get(key)
                        .and_then(|x| x.as_array())
                        .map(|a| {
                            a.iter()
                                .filter(|e| !(skip_deposits && vi(e, "type") == 3))
                                .map(|e| HEvent { ts: vi(e, "ts"), uid: vi(e, "uid"), amount: vf(e, amount_key) })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                st.payments = events("payments", "amount", false);
                st.invoices = events("invoices", "total", true);
                st.truncated = v.get("truncated").and_then(|x| x.as_bool()).unwrap_or(false);
                st.msg = None;
            }
            Ok(None) => {
                st.sel = 0;
                st.msg = Some("Endpoint /takeposext/cashhourly no encontrado".into());
            }
            Err(e) => {
                st.sel = 0;
                st.msg = Some(format!("{e:#}"));
            }
        }
        self.screen = Screen::Hourly(st);
    }

    pub(crate) fn key_hourly(&mut self, k: KeyEvent) {
        match k.code {
            KeyCode::Esc => self.screen = Screen::Sale,
            KeyCode::Left | KeyCode::Right => {
                if let Screen::Hourly(s) = &mut self.screen {
                    let n = s.users.len() + 1;
                    s.sel = if k.code == KeyCode::Right { (s.sel + 1) % n } else { (s.sel + n - 1) % n };
                }
            }
            KeyCode::PageUp | KeyCode::PageDown => {
                if let Screen::Hourly(s) = &mut self.screen {
                    let d = if k.code == KeyCode::PageDown { 86_400 } else { -86_400 };
                    s.from += d;
                    s.to += d;
                }
                self.refresh_hourly();
            }
            KeyCode::Char('u') | KeyCode::Char('U') => self.refresh_hourly(),
            KeyCode::Char('t') | KeyCode::Char('T') => {
                if let Screen::Hourly(s) = &mut self.screen {
                    s.show_payments = !s.show_payments;
                }
            }
            KeyCode::Char('r') | KeyCode::Char('R') => {
                if let Screen::Hourly(s) = &self.screen {
                    let f = Form::new(
                        FormKind::ReportRange,
                        "Rango del gráfico",
                        "Formato AAAA-MM-DD HH:MM (hora local)",
                        &[("Desde", fmt_ts(s.from), false), ("Hasta", fmt_ts(s.to), false)],
                    );
                    self.modal = Modal::Form(f);
                }
            }
            _ => {}
        }
    }

    // ---------- credit note (F3) ----------

    pub(crate) fn open_credit_note(&mut self) {
        if self.api.is_none() {
            return self.warn("Sin sesión");
        }
        self.modal = Modal::Form(Form::new(
            FormKind::CreditSource,
            "Nota crédito: factura de origen",
            "Ref o id de la factura. Vacío = últimas facturas de este terminal",
            &[("Factura", String::new(), false)],
        ));
    }

    pub(crate) fn start_credit_note(&mut self, id: i64) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let inv = match api.get_invoice(id) {
            Ok(v) => v,
            Err(e) => return self.err(e),
        };
        // A deposit (advance, type 3) is refunded through this same cycle: Dolibarr refuses a
        // payment on an invoice whose remainder is 0, so the money goes back as a credit note.
        let kind = vi(&inv, "type");
        if (kind != 0 && kind != 3) || vi(&inv, "status") < 1 {
            return self.warn("Solo una factura estándar o un anticipo validados admiten nota crédito");
        }
        let mut lines = vec![];
        if let Some(arr) = inv.get("lines").and_then(|l| l.as_array()) {
            for l in arr {
                // Advances applied as extra negative lines are not goods to return.
                if vi(l, "fk_remise_except") > 0 || vf(l, "subprice") < 0.0 {
                    continue;
                }
                let mut label = vs(l, "product_label");
                if label.is_empty() {
                    label = vs(l, "desc");
                }
                let lid = if vi(l, "id") != 0 { vi(l, "id") } else { vi(l, "rowid") };
                let qty = vf(l, "qty");
                lines.push(CnLine {
                    line_id: lid,
                    fk_product: vi(l, "fk_product"),
                    label,
                    desc: vs(l, "desc"),
                    qty_max: qty,
                    qty,
                    selected: true, // all selected by default
                    subprice: vf(l, "subprice"),
                    vat: vf(l, "tva_tx"),
                    remise: vf(l, "remise_percent"),
                    kind: vi(l, "product_type"),
                });
            }
        }
        if lines.is_empty() {
            return self.warn("La factura no tiene líneas que se puedan devolver");
        }
        self.modal = Modal::CreditNote(CreditNoteDlg { invoice_id: id, reference: vs(&inv, "ref"), socid: vi(&inv, "socid"), lines, sel: 0, dest: NcDest::Total });
    }

    pub(crate) fn modal_credit_note(&mut self, k: KeyEvent, mut d: CreditNoteDlg) -> Option<Modal> {
        let n = d.lines.len();
        match k.code {
            KeyCode::Esc => return None,
            KeyCode::Up | KeyCode::Down | KeyCode::Home | KeyCode::End => d.sel = Self::move_sel(k.code, d.sel, n),
            KeyCode::Char(' ') => d.lines[d.sel].selected = !d.lines[d.sel].selected,
            KeyCode::Char('a') | KeyCode::Char('A') => {
                let all = d.lines.iter().all(|l| l.selected);
                d.lines.iter_mut().for_each(|l| l.selected = !all);
            }
            KeyCode::Char('+') | KeyCode::Char('=') => {
                let l = &mut d.lines[d.sel];
                l.qty = (l.qty + 1.0).min(l.qty_max);
            }
            KeyCode::Char('-') | KeyCode::Char('_') => {
                let l = &mut d.lines[d.sel];
                l.qty = (l.qty - 1.0).max(1.0_f64.min(l.qty_max));
            }
            // The three destinations of a note: total (Enter, the default), partial (P, the
            // same cycle as any invoice) and leave (Esc above, nothing is created).
            KeyCode::Char('t') | KeyCode::Char('T') => {
                d.dest = NcDest::Total;
                if d.lines.iter().any(|l| l.selected) {
                    self.execute_credit_note(&d);
                    return None;
                }
                self.warn("Seleccione al menos una línea (Espacio)");
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                d.dest = NcDest::Partial;
                if d.lines.iter().any(|l| l.selected) {
                    self.execute_credit_note(&d);
                    return None;
                }
                self.warn("Seleccione al menos una línea (Espacio)");
            }
            KeyCode::Enter => {
                if !d.lines.iter().any(|l| l.selected) {
                    self.warn("Seleccione al menos una línea (Espacio)");
                } else {
                    d.dest = NcDest::Total;
                    self.execute_credit_note(&d);
                    return None;
                }
            }
            _ => {}
        }
        Some(Modal::CreditNote(d))
    }

    /// type = 2 invoice with fk_facture_source (lines keep the original price, inverted), then
    /// refunded whole (`NcDest::Total`) or handed to the normal payment cycle to refund in parts
    /// (`NcDest::Partial`), exactly like a standard invoice with a balance.
    fn execute_credit_note(&mut self, d: &CreditNoteDlg) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let note = format!("takepos-tui | NC de {} | cajero: {}", d.reference, self.user.name);
        let cn = match api.create_invoice(&Api::invoice_body(d.socid, 2, &self.cfg.terminal, &note, Some(d.invoice_id))) {
            Ok(id) => id,
            Err(e) => return self.err(e),
        };
        let wh = cash_wh(self);
        let built = (|| -> Result<()> {
            for l in d.lines.iter().filter(|l| l.selected) {
                let mut b = json!({
                    "desc": l.desc,
                    "qty": l.qty,
                    "subprice": -l.subprice,
                    "tva_tx": l.vat,
                    "product_type": l.kind,
                    "remise_percent": l.remise
                });
                if l.fk_product > 0 {
                    b["fk_product"] = json!(l.fk_product);
                }
                api.add_line(cn, &b)?;
            }
            api.validate_invoice(cn, wh)
        })();
        if let Err(e) = built {
            let _ = api.delete_invoice(cn); // still a draft: nothing is lost
            return self.err(e);
        }
        let reference = api.get_invoice(cn).map(|v| vs(&v, "ref")).unwrap_or_else(|_| format!("#{cn}"));
        let total = d.total();
        // Partial: validate and open the normal payment screen (refund mode), so the cashier
        // refunds it in parts with the same cycle as any invoice.
        if d.dest == NcDest::Partial {
            self.info(format!("Nota crédito {reference} por {}: reembolso parcial, indique el importe", money(total)));
            self.start_refund_payment(cn);
            return;
        }
        let outcome: Result<String> = self.pay_setup(&api).and_then(|ms| {
            let m = ms.iter().find(|m| m.cash).or(ms.first()).ok_or_else(|| anyhow!("sin métodos de pago"))?;
            if m.bank_id <= 0 {
                return Err(anyhow!("el método {} no tiene cuenta bancaria", m.label));
            }
            // Magnitude: Dolibarr books `type = 2` payments as negative itself, and it refuses an
            // amount above the note's remainder.
            let amount = api.get_invoice(cn).ok().map(|v| vf(&v, "remaintopay").abs()).filter(|a| *a > 0.005).unwrap_or(total);
            api.add_payment_amount(cn, m.id, m.bank_id, &reference, amount)?;
            Ok(format!("reembolsado en {}", m.label))
        });
        match outcome {
            Ok(how) => {
                let mut msg = format!("Nota crédito {reference} por {}: {how}", money(total));
                if self.cfg.auto_print && self.backend {
                    if let Ok(Some(v)) = api.print_invoice(cn, &self.cfg.terminal) {
                        let pm = Api::print_message(&v);
                        msg.push_str(if pm.starts_with("Impreso") { " · impresa" } else { " · ticket no impreso" });
                    }
                }
                self.info(msg);
            }
            Err(e) => self.warn(format!("Nota crédito {reference} VALIDADA pero falta cerrar el paso final: {e:#}. Complete desde Dolibarr.")),
        }
    }

    // ---------- advances (Alt+F6) ----------

    /// A customer is required (advances and credits belong to a thirdparty), but the terminal's
    /// default thirdparty is a valid one: many shops invoice advances to it.
    fn advance_customer(&mut self) -> Option<Customer> {
        match self.customer.clone() {
            Some(c) => Some(c),
            None => {
                self.warn("Seleccione un cliente (F6): los anticipos pertenecen a un tercero");
                None
            }
        }
    }

    pub(crate) fn modal_advance_menu(&mut self, k: KeyEvent, mut sel: usize) -> Option<Modal> {
        const N: usize = 3;
        let mut run = None;
        match k.code {
            KeyCode::Esc => return None,
            KeyCode::Enter => run = Some(sel),
            KeyCode::Char(c) if ('1'..='3').contains(&c) => run = Some(c as usize - '1' as usize),
            c => sel = Self::move_sel(c, sel, N),
        }
        match run {
            None => Some(Modal::AdvanceMenu(sel)),
            Some(0) => {
                if let (Some(c), Some(api)) = (self.advance_customer(), self.api()) {
                    self.drain = true;
                    match api.credits(c.id) {
                        Ok(v) => {
                            let items: Vec<Credit> = v.into_iter().filter(|x| !self.credits.iter().any(|a| a.id == x.id)).collect();
                            if items.is_empty() {
                                self.warn("El cliente no tiene anticipos/créditos disponibles");
                            } else {
                                self.modal = Modal::Credits { items, sel: 0 };
                            }
                        }
                        Err(e) => self.err(e),
                    }
                }
                None
            }
            Some(1) => {
                if self.advance_customer().is_some() {
                    self.modal = Modal::Form(Form::new(
                        FormKind::NewAdvance,
                        "Nuevo anticipo",
                        "Se factura el total como anticipo y se cobra ahora la cuota inicial; queda a crédito al completarse",
                        &[
                            ("Monto recibido (cuota inicial)", String::new(), true),
                            ("Total del anticipo (vacío = lo recibido)", String::new(), true),
                            ("Concepto", String::new(), false),
                        ],
                    ));
                }
                None
            }
            Some(_) => {
                self.credits.clear();
                self.info("Anticipos quitados de la venta");
                None
            }
        }
    }

    /// Reads the new-advance form: (total, initial installment, concept). The total defaults to the
    /// amount received; the installment can never be more than the total.
    fn advance_form(f: &Form) -> Result<(f64, f64, String)> {
        let initial = parse_amount(&f.values[0]).filter(|v| *v > 0.0).ok_or_else(|| anyhow!("Monto recibido inválido"))?;
        let total = if f.values[1].trim().is_empty() {
            initial
        } else {
            parse_amount(&f.values[1]).filter(|v| *v > 0.0).ok_or_else(|| anyhow!("Total del anticipo inválido"))?
        };
        if initial > total + 0.005 {
            return Err(anyhow!(
                "La cuota inicial ({}) no puede superar el total del anticipo ({})",
                money(initial),
                money(total)
            ));
        }
        Ok((total, initial, f.values[2].trim().to_string()))
    }

    /// Dictionary of payment terms as the list modal shows it ("sin condición" first).
    pub(crate) fn term_list(mut list: Vec<(i64, String, String, i64)>) -> Vec<PayTerm> {
        list.insert(0, (0, String::new(), "Sin condición".to_string(), 0));
        list.into_iter().map(|(id, _, label, days)| PayTerm { id, label, days }).collect()
    }

    /// Terms of a new advance: Enter creates the deposit invoice with that term, Esc returns to the
    /// form with its values untouched.
    pub(crate) fn modal_advance_terms(
        &mut self,
        k: KeyEvent,
        form: Form,
        items: Vec<PayTerm>,
        sel: usize,
        total: f64,
        initial: f64,
        concept: String,
    ) -> Option<Modal> {
        match k.code {
            KeyCode::Esc => Some(Modal::Form(form)),
            KeyCode::Enter => {
                let term = items.get(sel).cloned();
                match self.create_advance(total, initial, &concept, term.as_ref()) {
                    Ok(mut d) => {
                        if self.cfg.auto_print && self.backend {
                            self.do_print(&mut d);
                        }
                        self.screen = Screen::Done(d);
                    }
                    Err(e) => self.err(e),
                }
                None
            }
            c => {
                let sel = Self::move_sel(c, sel, items.len());
                Some(Modal::AdvanceTerms { form: Box::new(form), items, sel, total, initial, concept })
            }
        }
    }

    pub(crate) fn modal_credits(&mut self, k: KeyEvent, items: Vec<Credit>, sel: usize) -> Option<Modal> {
        match k.code {
            KeyCode::Esc => None,
            KeyCode::Enter => {
                if let Some(c) = items.get(sel).cloned() {
                    let (_, _, lines_total) = self.totals();
                    if self.credits_total() + c.amount_ttc > lines_total + 0.005 {
                        self.warn(format!("El anticipo ({}) supera el total de la venta ({})", money(c.amount_ttc), money(lines_total)));
                        return Some(Modal::Credits { items, sel });
                    }
                    self.info(format!("Anticipo aplicado: {}", money(c.amount_ttc)));
                    self.credits.push(c);
                }
                None
            }
            c => {
                let sel = Self::move_sel(c, sel, items.len());
                Some(Modal::Credits { items, sel })
            }
        }
    }

    /// Deposit invoice (type 3) → validate → cash payment → markAsCreditAvailable. `term` is the
    /// payment condition chosen for it (0 = none), so the due date follows it. Returns the receipt
    /// (the done screen) so the deposit invoice can be reviewed and printed like any other payment.
    fn create_advance(&mut self, total: f64, initial: f64, concept: &str, term: Option<&PayTerm>) -> Result<Done> {
        let cust = self.customer.clone().ok_or_else(|| anyhow!("Sin cliente"))?;
        let api = self.api.clone().ok_or_else(|| anyhow!("Sin sesión"))?;
        self.drain = true;
        let methods = self.pay_setup(&api)?;
        let m = methods.iter().find(|m| m.cash).or(methods.first()).ok_or_else(|| anyhow!("sin métodos de pago"))?.clone();
        if m.bank_id <= 0 {
            return Err(anyhow!("El método {} no tiene cuenta bancaria", m.label));
        }
        let note = format!("takepos-tui | anticipo | cajero: {}", self.user.name);
        let mut body = Api::invoice_body(cust.id, 3, &self.cfg.terminal, &note, None);
        body["cond_reglement_id"] = json!(term.map(|t| t.id).unwrap_or(0));
        body["mode_reglement_id"] = json!(m.id);
        let id = api.create_invoice(&body)?;
        let desc = if concept.is_empty() { "Anticipo".to_string() } else { format!("Anticipo - {concept}") };
        let built = api
            .add_line(id, &json!({ "desc": desc, "subprice": total, "qty": 1, "tva_tx": 0, "product_type": 1 }))
            .and_then(|_| api.validate_invoice(id, 0));
        if let Err(e) = built {
            let _ = api.delete_invoice(id);
            return Err(e);
        }
        let reference = api.get_invoice(id).map(|v| vs(&v, "ref")).unwrap_or_else(|_| format!("#{id}"));
        // The invoice carries the total; only the first installment is collected now.
        let pending = rd(total - initial);
        api.add_payment_amount(id, m.id, m.bank_id, &reference, initial)
            .map_err(|e| anyhow!("Anticipo {reference} validado pero el cobro de {} falló: {e:#}", money(initial)))?;
        let remain = api.get_invoice(id).map(|v| vf(&v, "remaintopay")).unwrap_or(pending);
        let when = match term {
            Some(t) if t.id > 0 => format!(" · condición: {}", t.text()),
            _ => String::new(),
        };
        let receipt = |method: String, pending: Option<f64>, note: String| Done {
            invoice_id: id,
            reference: reference.clone(),
            total,
            tendered: None,
            change: 0.0,
            method,
            refund: false,
            kind: 3,
            pending,
            note: Some(note),
            print_msg: None,
            doc: None,
        };
        if remain > 0.005 {
            return Ok(receipt(
                m.label.clone(),
                Some(remain),
                format!(
                    "Recibido {}{when}: al completar el saldo {} desde Alt+F5 queda a crédito",
                    money(initial),
                    money(remain)
                ),
            ));
        }
        // A paid deposit invoice is already available credit. Dolibarr answers "Already paid"
        // when there is nothing left to mark, so only fail when the invoice is really unpaid.
        if let Err(e) = api.mark_credit_available(id) {
            let paid = api.get_invoice(id).map(|v| vf(&v, "paye") >= 0.99).unwrap_or(false);
            if !paid {
                return Err(anyhow!("Anticipo {reference} cobrado pero no quedó como crédito: {e:#}"));
            }
        }
        Ok(receipt(
            m.label.clone(),
            None,
            format!("Recibido {}{when}: el anticipo ya está disponible (Alt+F6 → Aplicar)", money(total)),
        ))
    }

    // ---------- pending invoices: pay or add a partial payment (Alt+F5) ----------

    pub(crate) fn open_pending(&mut self) {
        if !matches!(self.screen, Screen::Sale) {
            return;
        }
        let Some(api) = self.api() else { return };
        self.drain = true;
        match api.list_pending(20, &self.cfg.terminal) {
            Ok(v) if !v.is_empty() => {
                let items = v.iter().map(|i| Draft { id: vi(i, "id"), reference: vs(i, "ref"), customer_id: vi(i, "socid"), total: vf(i, "total_ttc"), due_ts: invoice_due_ts(i) }).collect();
                self.modal = Modal::Drafts { items, sel: 0, kind: DraftKind::Pending };
            }
            Ok(_) => self.warn("No hay facturas pendientes de pago en este terminal"),
            Err(e) => self.err(e),
        }
    }

    /// Opens the payment screen for a validated invoice that is not fully paid (`paye` = 0).
    /// The sale in progress, if any, is untouched.
    pub(crate) fn start_pending_payment(&mut self, id: i64) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let inv = match api.get_invoice(id) {
            Ok(v) => v,
            Err(e) => return self.err(e),
        };
        let remain = vf(&inv, "remaintopay");
        if vi(&inv, "status") < 1 || vi(&inv, "paye") == 1 || remain <= 0.005 {
            return self.warn("La factura ya está pagada o no está validada");
        }
        // Standard sales and advances (deposits) with a pending installment are collected here.
        if !matches!(vi(&inv, "type"), 0 | 3) {
            return self.warn("Solo se cobran facturas estándar y anticipos con saldo");
        }
        let methods = match self.pay_setup(&api) {
            Ok(m) => m,
            Err(e) => return self.err(e),
        };
        let socid = vi(&inv, "socid");
        let cust = api.thirdparty(socid).ok().flatten();
        self.screen = Screen::Payment(Payment {
            invoice_id: id,
            total: vf(&inv, "total_ttc"),
            credits: 0.0,
            remain,
            methods,
            sel: 0,
            stage: PayStage::Choose,
            tender: String::new(),
            reference: vs(&inv, "ref"),
            validated: true,
            from_sale: false,
            made: vec![],
            note: Some(format!("Factura {}: pagado {} · saldo {}", vs(&inv, "ref"), money(rd(vf(&inv, "total_ttc") - remain)), money(remain))),
            error: None,
            socid,
            customer: cust.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| format!("#{socid}")),
            credit: cust.map(|c| c.credit).unwrap_or(0.0),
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
            kind: vi(&inv, "type"),
        });
    }

    /// Refund screen of a credit note: the same cycle as an invoice, with the amounts typed as
    /// magnitudes (Dolibarr books `type = 2` payments negative). Reached from the `Parcial` option
    /// of F3 and from `P` on a note that still has something to refund.
    pub(crate) fn start_refund_payment(&mut self, id: i64) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let inv = match api.get_invoice(id) {
            Ok(v) => v,
            Err(e) => return self.err(e),
        };
        let remain = vf(&inv, "remaintopay");
        if vi(&inv, "status") < 1 || remain > -0.005 {
            return self.warn("La nota crédito no tiene valor pendiente de reembolsar");
        }
        let methods = match self.pay_setup(&api) {
            Ok(m) => m,
            Err(e) => return self.err(e),
        };
        let socid = vi(&inv, "socid");
        let cust = api.thirdparty(socid).ok().flatten();
        let total = vf(&inv, "total_ttc");
        let reference = vs(&inv, "ref");
        self.screen = Screen::Payment(Payment {
            invoice_id: id,
            total,
            credits: 0.0,
            remain,
            methods,
            sel: 0,
            stage: PayStage::Choose,
            tender: String::new(),
            reference: reference.clone(),
            validated: true,
            from_sale: false,
            made: vec![],
            note: Some(format!("Nota crédito {reference}: reembolsado {} · pendiente {}", money(rd((total - remain).abs())), money(remain.abs()))),
            error: None,
            socid,
            customer: cust.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| format!("#{socid}")),
            credit: cust.map(|c| c.credit).unwrap_or(0.0),
            terms: vec![],
            term_sel: 0,
            discounts: vec![],
            disc_sel: 0,
            disc_amount: String::new(),
            disc_pick: None,
            refund: true,
            condition: invoice_terms(&inv),
            term_id: vi(&inv, "cond_reglement_id"),
            due_ts: invoice_due_ts(&inv),
            kind: vi(&inv, "type"),
        });
    }

    // ---------- search and load any invoice (F7) ----------

    pub(crate) fn open_invoice_search(&mut self) {
        if self.api.is_none() {
            return self.warn("Sin sesión");
        }
        self.modal = Modal::Form(Form::new(
            FormKind::InvoiceSearch,
            "Buscar factura",
            "Todos los campos son opcionales (vacío = las últimas 20). Fechas AAAA-MM-DD. Enter busca.",
            &[
                ("Referencia o número", String::new(), false),
                ("Cliente (nombre, código o NIT)", String::new(), false),
                ("Desde", String::new(), false),
                ("Hasta", String::new(), false),
            ],
        ));
    }

    /// Runs the search. One hit opens it directly; several open a list; none keeps the form open.
    pub(crate) fn submit_invoice_search(&mut self, f: Form) -> Option<Modal> {
        let Some(api) = self.api() else { return None };
        self.drain = true;
        let date = |s: &str| -> Result<Option<String>> {
            let t = s.trim();
            if t.is_empty() {
                return Ok(None);
            }
            let d: String = t.chars().filter(|c| *c != '-').collect();
            if d.len() == 8 && d.chars().all(|c| c.is_ascii_digit()) {
                Ok(Some(d))
            } else {
                Err(anyhow!("Fecha inválida: use AAAA-MM-DD"))
            }
        };
        let from = date(&f.values[2]);
        let to = date(&f.values[3]);
        let (from, to) = match (from, to) {
            (Ok(a), Ok(b)) => (a, b),
            (Err(e), _) => {
                self.err(e);
                return Some(Modal::Form(f));
            }
            (_, Err(e)) => {
                self.err(e);
                return Some(Modal::Form(f));
            }
        };
        let mut ids: Vec<i64> = vec![];
        let cust = f.values[1].trim().to_string();
        if !cust.is_empty() {
            match api.search_customers(&cust) {
                Ok(v) => {
                    ids = v.iter().map(|c| c.id).collect();
                    if ids.is_empty() {
                        self.warn("Ningún cliente coincide");
                        return Some(Modal::Form(f));
                    }
                }
                Err(e) => {
                    self.err(e);
                    return Some(Modal::Form(f));
                }
            }
        }
        match api.search_invoices(f.values[0].trim(), &ids, from.as_deref(), to.as_deref(), 20) {
            Ok(v) if v.len() == 1 => {
                self.open_invoice(vi(&v[0], "id"));
                None
            }
            Ok(v) if !v.is_empty() => {
                let items = v
                    .iter()
                    .map(|i| Draft { id: vi(i, "id"), reference: format!("{} {}", vs(i, "ref"), invoice_label(i)), customer_id: vi(i, "socid"), total: vf(i, "total_ttc"), due_ts: invoice_due_ts(i) })
                    .collect();
                self.modal = Modal::Drafts { items, sel: 0, kind: DraftKind::Search };
                None
            }
            Ok(_) => {
                self.warn("No se encontraron facturas con esos criterios");
                Some(Modal::Form(f))
            }
            Err(e) => {
                self.err(e);
                Some(Modal::Form(f))
            }
        }
    }

    /// Summary of the invoice being paid: same view as F7 but locked to review and print, so the
    /// payment screen (and its partial payments) is not lost. Esc returns to it.
    pub(crate) fn open_invoice_readonly(&mut self, id: i64) {
        self.open_invoice(id);
        if let Modal::Invoice(v) = &mut self.modal {
            v.readonly = true;
        }
    }

    /// Loads one invoice into a read-only view (lines, totals, payments).
    pub(crate) fn open_invoice(&mut self, id: i64) {
        let Some(api) = self.api() else { return };
        self.drain = true;
        let inv = match api.get_invoice(id) {
            Ok(v) => v,
            Err(e) => return self.err(e),
        };
        let socid = vi(&inv, "socid");
        let customer = api.thirdparty(socid).ok().flatten().map(|c| c.name).unwrap_or_else(|| format!("#{socid}"));
        let lines: Vec<(String, f64, f64)> = inv
            .get("lines")
            .and_then(|l| l.as_array())
            .map(|a| {
                a.iter()
                    .map(|l| {
                        let mut label = vs(l, "product_label");
                        if label.is_empty() {
                            label = vs(l, "desc");
                        }
                        (label, vf(l, "qty"), vf(l, "total_ttc"))
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Shape of /invoices/{id}/payments items is parsed defensively (amount, type, date).
        let payments: Vec<(String, f64, String)> = api
            .invoice_payments(id)
            .map(|v| v.iter().map(|p| (vs(p, "type"), vf(p, "amount"), vs(p, "date"))).collect())
            .unwrap_or_default();
        let total = vf(&inv, "total_ttc");
        let status = vi(&inv, "status");
        let paid = vf(&inv, "totalpaid");
        let remain = if status >= 1 { vf(&inv, "remaintopay") } else { total };
        let ts = if vi(&inv, "date_creation") > 0 { vi(&inv, "date_creation") } else { vi(&inv, "date") };
        self.modal = Modal::Invoice(InvoiceView {
            id,
            reference: vs(&inv, "ref"),
            kind: vi(&inv, "type"),
            status,
            paye: vi(&inv, "paye") == 1,
            customer,
            date: fmt_ts(ts),
            total,
            paid,
            remain,
            terms: invoice_terms(&inv),
            due_ts: invoice_due_ts(&inv),
            lines,
            payments,
            scroll: 0,
            readonly: false,
        });
    }

    /// Keys of the invoice view. Actions depend on the invoice state:
    /// P pay / add a payment (validated, balance > 0), N credit note (validated standard invoice),
    /// Enter or C load as the current sale (draft of this app), I print, G print and save the PDF.
    pub(crate) fn modal_invoice(&mut self, k: KeyEvent, mut v: InvoiceView) -> Option<Modal> {
        match k.code {
            KeyCode::Esc => return None,
            KeyCode::Up => v.scroll = v.scroll.saturating_sub(1),
            KeyCode::Down => {
                if v.scroll + 1 < v.lines.len() {
                    v.scroll += 1;
                }
            }
            KeyCode::PageUp => v.scroll = v.scroll.saturating_sub(8),
            KeyCode::PageDown => v.scroll = (v.scroll + 8).min(v.lines.len().saturating_sub(1)),
            // Opened from the payment screen: reviewing and printing only, so the payment in
            // progress (partial payments included) cannot be thrown away from here.
            KeyCode::Char('p') | KeyCode::Char('P') | KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Enter | KeyCode::Char('c') | KeyCode::Char('C')
                if v.readonly =>
            {
                self.warn("Está en el cobro: Enter/Esc vuelven a la pantalla de pago");
            }
            KeyCode::Char('p') | KeyCode::Char('P') => {
                // A credit note is refunded with the same cycle as an invoice, in parts if needed.
                if v.kind == 2 && v.remain < -0.005 {
                    self.start_refund_payment(v.id);
                    return None;
                }
                if v.status >= 1 && v.kind == 0 && !v.paye && v.remain > 0.005 {
                    self.start_pending_payment(v.id);
                    return None;
                }
                self.warn("La factura no tiene saldo pendiente");
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                // A deposit (advance) cannot take a payment once paid: its money goes back as a
                // credit note, so it enters the same cycle as a standard invoice.
                if v.status >= 1 && (v.kind == 0 || v.kind == 3) {
                    self.start_credit_note(v.id);
                    return None;
                }
                self.warn("Solo una factura estándar o un anticipo validados admiten nota crédito");
            }
            KeyCode::Enter | KeyCode::Char('c') | KeyCode::Char('C') => {
                if v.status != 0 {
                    self.warn("Solo un borrador se puede cargar como venta");
                } else if v.reference.contains("PROV-POS") {
                    self.warn("Es un borrador de TakePOS web: se gestiona allá (al reemplazarlo se perdería su mesa)");
                } else if !self.lines.is_empty() {
                    self.warn("Congele o anule la venta actual antes de cargar otra");
                } else if let Some(api) = self.api() {
                    self.load_draft(&api, v.id);
                    return None;
                }
            }
            KeyCode::Char('i') | KeyCode::Char('I') => self.reprint(v.id, &v.reference, false),
            KeyCode::Char('g') | KeyCode::Char('G') => self.reprint(v.id, &v.reference, true),
            _ => {}
        }
        Some(Modal::Invoice(v))
    }

    /// Reprints through the backend; with `save` also writes the returned PDF to the current directory.
    fn reprint(&mut self, id: i64, reference: &str, save: bool) {
        if !self.backend {
            return self.warn("Requiere el módulo backend takeposext");
        }
        let Some(api) = self.api() else { return };
        self.drain = true;
        match api.print_invoice(id, &self.cfg.terminal) {
            Ok(Some(v)) => {
                let mut msg = Api::print_message(&v);
                if save {
                    if let Some(doc) = v.get("document") {
                        let d = Done {
                            invoice_id: id,
                            reference: reference.to_string(),
                            refund: false,
                            total: 0.0,
                            tendered: None,
                            change: 0.0,
                            method: String::new(),
                            kind: 0,
                            pending: None,
                            note: None,
                            print_msg: None,
                            doc: Some((vs(doc, "filename"), vs(doc, "base64"))),
                        };
                        msg = save_doc(&d);
                    }
                }
                self.info(msg);
            }
            Ok(None) => self.warn("Módulo backend takeposext no instalado"),
            Err(e) => self.err(e),
        }
    }
}

/// "[Factura · pendiente]" style label used in the invoice search list.
fn invoice_label(i: &Value) -> String {
    let kind = match vi(i, "type") {
        2 => "NC",
        3 => "Anticipo",
        _ => "Factura",
    };
    let state = match (vi(i, "status"), vi(i, "paye")) {
        (0, _) => "borrador",
        (3, _) => "abandonada",
        (2, _) | (_, 1) => "pagada",
        _ => "pendiente",
    };
    format!("[{kind} · {state}]")
}
