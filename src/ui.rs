//! Rendering only. No state changes here.

use crate::api::*;
use crate::app::*;
use crate::flows::{fmt_ts, hour_buckets, HourlyState, ReportState};
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Bar, BarChart, BarGroup, Block, Borders, Clear, List, ListItem, ListState, Paragraph, Row, Table, TableState, Wrap};
use ratatui::Frame;
use serde_json::Value;

const ACCENT: Color = Color::Cyan;

pub fn draw(f: &mut Frame, app: &App) {
    match &app.screen {
        Screen::Login(l) => return draw_login(f, l),
        Screen::Settings(s) => return draw_settings(f, s),
        Screen::Sale => draw_sale(f, app),
        Screen::Payment(p) => draw_payment(f, app, p),
        Screen::Done(d) => draw_done(f, d),
        Screen::Report(r) => draw_report(f, app, r),
        Screen::Hourly(h) => draw_hourly(f, app, h),
    }
    draw_modal(f, app);
}

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height - h) / 2, width: w, height: h }
}

fn block(title: &str) -> Block<'_> {
    Block::default().borders(Borders::ALL).title(format!(" {title} ")).border_style(Style::default().fg(ACCENT))
}

fn shortcuts(f: &mut Frame, area: Rect, text: &str) {
    f.render_widget(Paragraph::new(text).style(Style::default().bg(Color::DarkGray).fg(Color::White)), area);
}

fn status_line(f: &mut Frame, area: Rect, app: &App) {
    let (txt, err) = app.status.clone().unwrap_or_default();
    f.render_widget(Paragraph::new(txt).style(Style::default().fg(if err { Color::Red } else { Color::Green })), area);
}

fn bold(s: String) -> Span<'static> {
    Span::styled(s, Style::default().add_modifier(Modifier::BOLD))
}

// ---------- login / settings ----------

fn draw_login(f: &mut Frame, l: &LoginForm) {
    let area = centered(f.area(), 64, 14);
    f.render_widget(Clear, area);
    let field = |label: &str, value: String, on: bool| -> Vec<Line<'static>> {
        let st = if on { Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD) } else { Style::default() };
        vec![Line::from(Span::styled(format!("{label}:"), st)), Line::from(Span::styled(format!("  {}{}", value, if on { "█" } else { "" }), st))]
    };
    let mut lines = vec![Line::from("Ingrese con su usuario de Dolibarr."), Line::from("La contraseña no se guarda ni se muestra; ningún usuario queda preseleccionado."), Line::from("")];
    lines.extend(field("Usuario", l.user.clone(), l.idx == 0));
    lines.extend(field("Contraseña", "•".repeat(l.pass.chars().count()), l.idx == 1));
    lines.push(Line::from(""));
    if let Some((m, err)) = &l.msg {
        lines.push(Line::from(Span::styled(m.clone(), Style::default().fg(if *err { Color::Red } else { Color::Green }))));
    }
    lines.push(Line::from("Enter siguiente/ingresar · Tab cambia campo · Ctrl+U borra · Esc salir"));
    f.render_widget(Paragraph::new(lines).block(block("TAKEPOS · TUI — Ingreso")).wrap(Wrap { trim: false }), area);
}

fn draw_settings(f: &mut Frame, s: &SettingsForm) {
    let labels = [
        "URL base de la API (…/api/index.php)",
        "Entidad",
        "Terminal TakePOS (nº)",
        "Decimales (precisión de montos)",
        "Paso de redondeo del descuento (0 = sin redondeo)",
        "Anticipos: aplicar como  [línea | pago]   (←/→)",
        "Imprimir automáticamente al cobrar   [si | no]   (←/→)",
        "Cliente por defecto (id, opcional)",
        "Almacén para validar (id, opcional)",
    ];
    let area = centered(f.area(), 96, 32);
    f.render_widget(Clear, area);
    let mut lines = vec![];
    for (i, lab) in labels.iter().enumerate() {
        let sel = i == s.idx;
        let st = if sel { Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD) } else { Style::default() };
        lines.push(Line::from(Span::styled(format!("{lab}:"), st)));
        lines.push(Line::from(Span::styled(format!("  {}{}", s.fields[i], if sel && !matches!(i, 5 | 6) { "█" } else { "" }), st)));
    }
    lines.push(Line::from(""));
    if s.fields[0].trim_start().starts_with("http://") {
        lines.push(Line::from(Span::styled("⚠ HTTP sin cifrar: la API key viajaría en claro. Use https://.", Style::default().fg(Color::Yellow))));
    }
    if let Some((m, err)) = &s.msg {
        lines.push(Line::from(Span::styled(m.clone(), Style::default().fg(if *err { Color::Red } else { Color::Green }))));
    }
    lines.push(Line::from("Tab/↑↓ Campo   Ctrl+T Probar servidor   Ctrl+S o F10 Guardar   Esc Cancelar"));
    f.render_widget(Paragraph::new(lines).block(block("Configuración (admin)")).wrap(Wrap { trim: false }), area);
}

// ---------- sale ----------

fn draw_sale(f: &mut Frame, app: &App) {
    let rows = Layout::vertical([Constraint::Length(3), Constraint::Length(3), Constraint::Min(5), Constraint::Length(1), Constraint::Length(1)]).split(f.area());

    let cust = app.customer.as_ref().map(|c| c.name.as_str()).unwrap_or("— (F6)");
    let credit = app
        .customer
        .as_ref()
        .map(|c| c.credit)
        .filter(|c| *c > 0.005)
        .map(|c| format!(" │ Dto. disp.: {}", money(c)))
        .unwrap_or_default();
    let draft = app.draft_id.map(|d| format!(" │ Borrador #{d}")).unwrap_or_default();
    // The terminal name usually is "Terminal 1" already: do not print it twice.
    let own = format!("Terminal {}", app.cfg.terminal);
    let tname = if app.tp.name.is_empty() || app.tp.name.eq_ignore_ascii_case(&own) { String::new() } else { format!(" {}", app.tp.name) };
    let header = format!("Usuario: {} │ {}{} │ Cliente: {}{}{}", app.user.name, own, tname, cust, credit, draft);
    f.render_widget(Paragraph::new(header).block(block("TAKEPOS · TUI")), rows[0]);

    let focused = app.focus == Focus::Lookup;
    let lb = Block::default()
        .borders(Borders::ALL)
        .title(" Código de barras / referencia / descripción (Alt+F7) ")
        .border_style(Style::default().fg(if focused { Color::Yellow } else { Color::Gray }));
    f.render_widget(Paragraph::new(app.lookup.as_str()).block(lb), rows[1]);
    if focused && matches!(app.modal, Modal::None) {
        f.set_cursor_position((rows[1].x + 1 + app.lookup.chars().count() as u16, rows[1].y + 1));
    }

    let cols = Layout::horizontal([Constraint::Min(40), Constraint::Length(32)]).split(rows[2]);
    let header_row = Row::new(["#", "Ref", "Descripción", "Cant", "P.Unit", "IVA%", "Dto $", "Total"]).style(Style::default().add_modifier(Modifier::BOLD).fg(ACCENT));
    let body: Vec<Row> = app
        .lines
        .iter()
        .enumerate()
        .map(|(i, l)| {
            let dto = if l.discount_amt > 0.0 { money(l.discount_amt) } else if l.discount_pct > 0.0 { format!("{}%", l.discount_pct) } else { String::new() };
            Row::new(vec![
                format!("{}", i + 1),
                l.product.reference.clone(),
                l.product.label.clone(),
                format!("{}", l.qty),
                money(l.product.price_ttc()),
                format!("{}", l.product.vat),
                dto,
                money(l.ttc()),
            ])
        })
        .collect();
    let widths = [
        Constraint::Length(3),
        Constraint::Length(14),
        Constraint::Min(14),
        Constraint::Length(6),
        Constraint::Length(12),
        Constraint::Length(5),
        Constraint::Length(10),
        Constraint::Length(13),
    ];
    let hl = if app.focus == Focus::Lines { Style::default().bg(Color::Yellow).fg(Color::Black) } else { Style::default().add_modifier(Modifier::UNDERLINED) };
    let table = Table::new(body, widths).header(header_row).row_highlight_style(hl).block(block("Líneas de la venta"));
    let mut ts = TableState::default();
    if !app.lines.is_empty() {
        ts.select(Some(app.line_sel));
    }
    f.render_stateful_widget(table, cols[0], &mut ts);

    let (ht, tva, ttc) = app.totals();
    let credits = app.credits_total();
    let mut txt = vec![
        Line::from(format!("Líneas:    {}", app.lines.len())),
        Line::from(format!("Subtotal:  {}", money(ht))),
        Line::from(format!("IVA:       {}", money(tva))),
    ];
    if credits > 0.0 {
        txt.push(Line::from(Span::styled(format!("Anticipos: -{}", money(credits)), Style::default().fg(Color::Magenta))));
    }
    txt.push(Line::from(""));
    txt.push(Line::from(Span::styled(format!("TOTAL: {}", money(rd(ttc - credits))), Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow))));
    f.render_widget(Paragraph::new(txt).block(block("Totales")), cols[1]);

    status_line(f, rows[3], app);
    let hints = if app.focus == Focus::Lines {
        " ↑↓ Mover  Enter Cantidad/Descuento  Del Eliminar  Ins Duplicar  Esc/Tab Volver  F12 Totalizar"
    } else {
        " F1 Ayuda F2 Usuario F3 N.crédito F4 Congelar F5 Recuperar F6 Cliente F8 Horas F9 Caja F12 Totalizar Alt+F6 Anticipos Alt+O Más"
    };
    shortcuts(f, rows[4], hints);
}

fn list_modal(f: &mut Frame, title: &str, items: Vec<String>, sel: usize, w: u16) {
    let area = centered(f.area(), w, (items.len() as u16 + 4).min(22));
    f.render_widget(Clear, area);
    let list = List::new(items.into_iter().map(ListItem::new).collect::<Vec<_>>()).block(block(title)).highlight_style(Style::default().bg(Color::Yellow).fg(Color::Black));
    let mut st = ListState::default();
    st.select(Some(sel));
    f.render_stateful_widget(list, area, &mut st);
}

fn draw_modal(f: &mut Frame, app: &App) {
    match &app.modal {
        Modal::None => {}
        Modal::Help => {
            let text = "\
VENTA
 F2 Cambiar usuario     F3 Nota crédito        F4 Congelar venta
 F5 Recuperar última    F6 Cliente             F12 Totalizar / pago
 F8 Ventas por hora     F9 Cierre de caja      Alt+O Más funciones
 Alt+F2 Consultas       Alt+F3 Pre-liquidación Alt+F6 Anticipos
 Alt+F5 Facturas pendientes de pago (abonar)
 F7 Buscar factura (ref, cliente, fechas) y abrirla: pagar, nota crédito, imprimir
 Alt+F7 Captura de ítem Alt+F10 Menú           Alt+F12 Anular venta

LÍNEAS  Tab/Esc alternar código <-> líneas · ↑↓ mover
 Enter  cantidad y descuento $ (IVA incl., ≥ precio mínimo)
 Del    eliminar (S/Y)     Ins o Ctrl+D  duplicar línea

PAGO  ↑↓ o 1-9 método, Enter; digite el monto (abono parcial) o Enter vacío = saldo
      completo (pide confirmar). Los abonos se apilan, también con otros métodos.
CIERRE (F9)  ←/→ usuario · R rango · N abrir caja · C cerrar caja
HORAS  (F8)  ←/→ usuario · T pagos/facturación · PgUp/PgDn día · R rango
NOTA CRÉDITO  Espacio marca · +/- cantidad · T total · P parcial · Esc salir · A todo
Esc cancela cualquier diálogo sin cambiar la venta. Ctrl+Q sale.";
            let area = centered(f.area(), 82, 28);
            f.render_widget(Clear, area);
            f.render_widget(Paragraph::new(text).block(block("Ayuda (F1)")), area);
        }
        Modal::Menu(sel) => list_modal(f, "Otras funciones (Alt+O)", MENU.iter().enumerate().map(|(i, m)| format!("{:>2}. {}", i + 1, m)).collect(), *sel, 58),
        Modal::AdvanceMenu(sel) => list_modal(
            f,
            "Anticipos (Alt+F6)",
            vec!["1. Aplicar anticipo/crédito disponible".into(), "2. Nuevo anticipo (recibir dinero)".into(), "3. Quitar anticipos aplicados".into()],
            *sel,
            56,
        ),
        Modal::Results { items, sel } => list_modal(
            f,
            "Resultados (Enter agrega · Esc corrige)",
            items.iter().map(|p| format!("{:<14} {:<30} {:<9} {}", p.reference, p.label, stock_label(p), money(p.price_ttc()))).collect(),
            *sel,
            86,
        ),
        Modal::AdvanceTerms { items, sel, .. } => list_modal(
            f,
            "Condición de pago del anticipo (Enter crea · Esc vuelve)",
            items.iter().map(|t| t.text()).collect(),
            *sel,
            62,
        ),
        Modal::Credits { items, sel } => list_modal(
            f,
            "Anticipos / créditos disponibles (Enter aplica)",
            items.iter().map(|c| format!("{:<16} {:>14}  {}", c.reference, money(c.amount_ttc), c.description)).collect(),
            *sel,
            80,
        ),
        Modal::Drafts { items, sel, kind } => list_modal(
            f,
            match kind {
                DraftKind::Frozen => "Ventas congeladas (Enter recupera)",
                DraftKind::CreditSource => "Facturas recientes (Enter elige origen)",
                DraftKind::Pending => "Facturas pendientes de pago (Enter para abonar/pagar)",
                DraftKind::Search => "Resultados de la búsqueda (Enter abre la factura)",
            },
            items
                .iter()
                .map(|d| format!("{:<34} cliente #{:<6} {:>14}  {}", d.reference, d.customer_id, money(d.total), due_badge(d.due_ts)))
                .collect(),
            *sel,
            84,
        ),
        Modal::Form(fm) => {
            let area = centered(f.area(), 70, (fm.labels.len() as u16 * 2 + 6).min(20));
            f.render_widget(Clear, area);
            let mut lines = vec![Line::from(Span::styled(fm.hint.clone(), Style::default().fg(Color::Gray))), Line::from("")];
            for (i, lab) in fm.labels.iter().enumerate() {
                let sel = i == fm.idx;
                let st = if sel { Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD) } else { Style::default() };
                lines.push(Line::from(Span::styled(format!("{lab}:"), st)));
                lines.push(Line::from(Span::styled(format!("  {}{}", fm.values[i], if sel { "█" } else { "" }), st)));
            }
            lines.push(Line::from("Tab campo · Enter confirma · Esc cancela"));
            f.render_widget(Paragraph::new(lines).block(block(&fm.title)).wrap(Wrap { trim: true }), area);
        }
        Modal::Confirm(kind) => {
            let msg = match kind {
                ConfirmKind::DeleteLine => "¿Eliminar la línea seleccionada?",
                ConfirmKind::CancelSale => "¿Anular la venta actual? (se borra el borrador del servidor)",
                ConfirmKind::Quit => "Hay una venta en curso sin congelar. ¿Salir y perderla?",
                ConfirmKind::Logout => "Hay una venta en curso. ¿Cambiar de usuario y anularla?",
                ConfirmKind::OpenCash => "No existe control de caja para hoy en este terminal.\n¿Crearlo ahora (apertura de caja)?",
            };
            let area = centered(f.area(), 64, 7);
            f.render_widget(Clear, area);
            f.render_widget(Paragraph::new(format!("{msg}\n\n[S] Sí    [Esc/N] No")).block(block("Confirmar")).wrap(Wrap { trim: true }), area);
        }
        Modal::Customer { query, items, sel, new_name, .. } => {
            let area = centered(f.area(), 76, (items.len() as u16 + 6).clamp(8, 20));
            f.render_widget(Clear, area);
            let mut lines = vec![];
            match new_name {
                Some(n) => lines.push(Line::from(format!("NUEVO CLIENTE — nombre: {n}█"))),
                None => lines.push(Line::from(format!("Buscar (nombre / código / NIT): {query}█"))),
            }
            lines.push(Line::from(""));
            for (i, c) in items.iter().enumerate() {
                let st = if i == *sel { Style::default().bg(Color::Yellow).fg(Color::Black) } else { Style::default() };
                let credit = if c.credit > 0.005 { format!("  crédito {}", money(c.credit)) } else { String::new() };
                lines.push(Line::from(Span::styled(format!("{:<34} {:<12} {}{}", c.name, c.code, c.tax_id, credit), st)));
            }
            f.render_widget(Paragraph::new(lines).block(block("Cliente (F6) · Enter busca/elige · Ctrl+N crea · Esc cancela")), area);
        }
        Modal::Consult { input, result } => {
            let area = centered(f.area(), 90, (result.len() as u16 + 6).clamp(7, 16));
            f.render_widget(Clear, area);
            let mut lines = vec![Line::from(format!("Código / referencia / texto: {input}█")), Line::from("")];
            lines.extend(result.iter().map(|r| Line::from(r.clone())));
            f.render_widget(Paragraph::new(lines).block(block("Consultas (Alt+F2) · Esc cierra")), area);
        }
        Modal::Preview => {
            let (ht, tva, ttc) = app.totals();
            let area = centered(f.area(), 44, 8);
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(format!("Subtotal: {}\nIVA:      {}\nTOTAL:    {}\n\nEnter/Esc cierra", money(ht), money(tva), money(ttc))).block(block("Pre-liquidación (Alt+F3)")),
                area,
            );
        }
        Modal::Invoice(v) => {
            let area = centered(f.area(), 96, 30);
            f.render_widget(Clear, area);
            let kind = match v.kind {
                2 => "Nota crédito",
                3 => "Anticipo",
                _ => "Factura",
            };
            let state = match (v.status, v.paye) {
                (0, _) => "BORRADOR",
                (3, _) => "ABANDONADA",
                (2, _) | (_, true) => "PAGADA",
                // A credit note with a negative balance is money still to give back, not a sale.
                _ if v.kind == 2 && v.remain < -0.005 => "POR REEMBOLSAR",
                _ => "PENDIENTE DE PAGO",
            };
            let mut lines = vec![
                Line::from(vec![bold(format!("{kind} {}  ", v.reference)), Span::styled(state.to_string(), Style::default().fg(Color::Yellow))]),
                Line::from(format!("Cliente: {}   Fecha: {}", v.customer, v.date)),
                Line::from(format!("Total: {}   Pagado: {}   Saldo: {}", money(v.total), money(v.paid), money(v.remain))),
                due_line(&v.terms, v.due_ts),
                Line::from(""),
                Line::from(Span::styled(format!("Líneas ({}) — ↑↓ desplaza", v.lines.len()), Style::default().fg(ACCENT))),
            ];
            for (label, qty, total) in v.lines.iter().skip(v.scroll).take(10) {
                lines.push(Line::from(format!("  {:<54} {:>6} {:>16}", label.chars().take(54).collect::<String>(), qty, money(*total))));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled("Pagos", Style::default().fg(ACCENT))));
            if v.payments.is_empty() {
                lines.push(Line::from("  (ninguno)"));
            }
            for (method, amount, when) in v.payments.iter().take(5) {
                lines.push(Line::from(format!("  {:<14} {:>16}  {}", method, money(*amount), when)));
            }
            lines.push(Line::from(""));
            let mut hint = Vec::new();
            if v.readonly {
                // Opened from the payment screen: review and print only.
                hint.push("Vista del cobro: se cobra en la pantalla de pago");
            } else {
                if v.status == 0 {
                    hint.push("Enter/C cargar como venta");
                }
                if v.kind == 2 && v.remain < -0.005 {
                    hint.push("P reembolsar (total o en partes)");
                }
                if v.status >= 1 && (v.kind == 0 || v.kind == 3) && !v.paye && v.remain > 0.005 {
                    hint.push("P pagar/abonar");
                }
                if v.status >= 1 && (v.kind == 0 || v.kind == 3) && v.paye {
                    hint.push("N nota crédito (devolución)");
                }
            }
            hint.push("I imprimir");
            hint.push("G guardar PDF");
            hint.push(if v.readonly { "Esc vuelve al cobro" } else { "Esc cierra" });
            lines.push(Line::from(hint.join(" · ")));
            f.render_widget(Paragraph::new(lines).block(block("Factura")), area);
        }
        Modal::CreditNote(d) => {
            let area = centered(f.area(), 92, (d.lines.len() as u16 + 9).min(28));
            f.render_widget(Clear, area);
            let mut lines = vec![
                Line::from(format!("Factura origen: {}", d.reference)),
                Line::from(format!(
                    "Destino:  {}",
                    match d.dest {
                        NcDest::Total => "[x] Total (Enter/T)   [ ] Parcial (P)   · Esc salir",
                        NcDest::Partial => "[ ] Total (Enter/T)   [x] Parcial (P)   · Esc salir",
                    }
                )),
                Line::from(""),
            ];
            for (i, l) in d.lines.iter().enumerate() {
                let st = if i == d.sel { Style::default().bg(Color::Yellow).fg(Color::Black) } else { Style::default() };
                lines.push(Line::from(Span::styled(format!("[{}] {:<44} cant {:>5} / {:<5}", if l.selected { "x" } else { " " }, l.label.chars().take(44).collect::<String>(), l.qty, l.qty_max), st)));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(format!("TOTAL NOTA CRÉDITO: {}", money(d.total())), Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow))));
            lines.push(Line::from("Espacio marca · +/- cantidad · A todo · Enter/T reembolso total · P reembolso parcial · Esc salir"));
            f.render_widget(Paragraph::new(lines).block(block("Nota crédito (F3)")), area);
        }
    }
}

// ---------- payment / done ----------

fn draw_payment(f: &mut Frame, app: &App, p: &Payment) {
    let rows = Layout::vertical([Constraint::Length(9), Constraint::Min(4), Constraint::Length(6), Constraint::Length(1)]).split(f.area());
    let due = p.due();
    let mut head = vec![Line::from(Span::styled(
        format!("{}: {}", if p.refund { "SALDO A REEMBOLSAR" } else { "SALDO A PAGAR" }, money(due)),
        Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow),
    ))];
    head.push(Line::from(format!(
        "Total factura: {}   Pagado: {}{}",
        money(p.total),
        money(p.paid()),
        if p.credits > 0.0 { format!("   Anticipos como pago: -{}", money(p.credits)) } else { String::new() }
    )));
    head.push(Line::from(format!(
        "Cliente: {}   Cuenta: {}",
        app.customer.as_ref().map(|c| c.name.as_str()).unwrap_or("—"),
        p.methods.get(p.sel).map(|m| m.bank_label.as_str()).unwrap_or("—")
    )));
    if p.made.is_empty() {
        head.push(Line::from("Abonos registrados en esta pantalla: ninguno"));
    } else {
        head.push(Line::from(format!("Abonos: {}", p.made.iter().map(|(l, a)| format!("{l} {}", money(*a))).collect::<Vec<_>>().join(" · "))));
    }
    if p.credit > 0.005 {
        head.push(Line::from(Span::styled(format!("Dto. disp. de {}: {}", p.customer, money(p.credit)), Style::default().fg(ACCENT))));
    }
    if !p.condition.is_empty() || p.due_ts > 0 {
        head.push(due_line(&p.condition, p.due_ts));
    }
    head.push(Line::from(if p.refund {
        "Nota crédito validada: los reembolsos se apilan hasta devolver el total."
    } else if p.validated {
        "Factura validada: ya no se puede editar la venta; los pagos se apilan hasta saldar."
    } else {
        "Borrador listo (Esc regresa a la venta)."
    }));
    f.render_widget(Paragraph::new(head).block(block("Pago (F12)")), rows[0]);

    let items: Vec<ListItem> = p.methods.iter().enumerate().map(|(i, m)| ListItem::new(format!("{}. {}", i + 1, m.label))).collect();
    let list = List::new(items).block(block("Método de pago")).highlight_style(Style::default().bg(Color::Yellow).fg(Color::Black));
    let mut st = ListState::default();
    st.select(Some(p.sel));
    f.render_stateful_widget(list, rows[1], &mut st);

    let method = p.methods.get(p.sel).map(|m| m.label.clone()).unwrap_or_default();
    let cash = p.methods.get(p.sel).map(|m| m.cash).unwrap_or(false);
    let mut body: Vec<Line> = vec![];
    match p.stage {
        PayStage::Choose => body.push(Line::from(if due <= 0.005 { "Los anticipos cubren el saldo: Enter para completar" } else { "Enter selecciona el método y pasa al monto" })),
        PayStage::Amount => {
            body.push(Line::from(format!("{method} — monto recibido: {}█   (vacío = saldo completo {})", p.tender, money(due))));
            if let Some(a) = parse_amount(&p.tender) {
                if a + 0.005 < due {
                    body.push(Line::from(format!("Abono parcial: quedaría un saldo de {}", money(due - a))));
                } else if cash {
                    body.push(Line::from(format!("Cambio: {}", money(a - due))));
                }
            }
            body.push(Line::from("Enter confirma · Esc cambia de método"));
        }
        PayStage::ConfirmFull => {
            body.push(Line::from(Span::styled(format!("¿Pagar el saldo completo de {} con {}?", money(due), method), Style::default().add_modifier(Modifier::BOLD))));
            body.push(Line::from("[S] Sí    [Esc/N] No"));
        }
        PayStage::ConfirmLeave => {
            body.push(Line::from(Span::styled(format!("La factura queda pendiente con saldo {}. ¿Salir?", money(due)), Style::default().add_modifier(Modifier::BOLD))));
            body.push(Line::from("Podrá abonar desde Alt+O → Facturas pendientes (Alt+F5).   [S] Sí    [Esc/N] No"));
        }
        PayStage::NoPayTerms => {
            let title = if p.validated {
                "Condición de pago de la factura (ya está validada)"
            } else {
                "Validar sin cobrar: elija la condición de pago"
            };
            body.push(Line::from(Span::styled(title, Style::default().add_modifier(Modifier::BOLD))));
            let first = p.term_sel.saturating_sub(2);
            for (i, t) in p.terms.iter().enumerate().skip(first).take(4) {
                let mark = if i == p.term_sel { "▶" } else { " " };
                body.push(Line::from(format!("{mark} {}. {}", i + 1, t.text())));
            }
            body.push(Line::from("↑↓/1-9 elige · Enter confirma · Esc vuelve"));
        }
        PayStage::NoPayConfirm => {
            let what = if p.validated { format!("¿Fijar la condición de pago de {}?", p.reference) } else { format!("¿Validar {} sin cobrar {}?", p.reference, money(due)) };
            body.push(Line::from(Span::styled(what, Style::default().add_modifier(Modifier::BOLD))));
            body.push(Line::from(format!(
                "Condición: {}",
                p.terms.get(p.term_sel).map(|t| t.text()).unwrap_or_else(|| "sin condición".to_string())
            )));
            body.push(Line::from(format!("Saldo {} pendiente: se cobra aquí o desde Alt+F5.", money(due))));
            body.push(Line::from("[S] Sí    [Esc/N] No, elegir otra condición"));
        }
        PayStage::DiscountPick => {
            body.push(Line::from(Span::styled(format!("Descuentos de {} ({})", p.customer, money(p.credit)), Style::default().add_modifier(Modifier::BOLD))));
            let first = p.disc_sel.saturating_sub(2);
            for (i, c) in p.discounts.iter().enumerate().skip(first).take(3) {
                let mark = if i == p.disc_sel { "▶" } else { " " };
                body.push(Line::from(format!("{mark} {}. {}  {}  {}", i + 1, c.reference, money(c.amount_ttc), c.description)));
            }
            body.push(Line::from("↑↓/1-9 elige · Enter fija el monto · Esc vuelve"));
        }
        PayStage::DiscountAmount => {
            let credit = p.disc_pick.as_ref().map(|c| c.amount_ttc).unwrap_or(0.0);
            let cap = credit.min(p.due().max(0.0));
            let label = p.disc_pick.as_ref().map(|c| c.reference.clone()).unwrap_or_default();
            body.push(Line::from(Span::styled(format!("{label} — monto a aplicar: {}█", p.disc_amount), Style::default().add_modifier(Modifier::BOLD))));
            body.push(Line::from(format!(
                "Máximo {} = menor entre el crédito ({}) y el saldo ({}). Si aplica menos, el resto queda disponible.",
                money(cap),
                money(credit),
                money(p.due())
            )));
            body.push(Line::from("Enter aplica · Backspace borra · Esc vuelve"));
        }
    }
    if let Some(n) = &p.note {
        body.push(Line::from(Span::styled(n.clone(), Style::default().fg(Color::Green))));
    }
    if let Some(e) = &p.error {
        body.push(Line::from(Span::styled(e.clone(), Style::default().fg(Color::Red))));
    }
    f.render_widget(Paragraph::new(body).block(block("Monto")).wrap(Wrap { trim: true }), rows[2]);
    let v_hint = if p.refund { "" } else if p.validated { "  V condición de pago" } else { "  V validar sin pago" };
    shortcuts(f, rows[3], &format!(" ↑↓/1-9 Método  Enter Confirmar{v_hint}  D descuento  I factura/imprimir  Esc Atrás"));
}

fn draw_done(f: &mut Frame, d: &Done) {
    let extra = d.pending.is_some() as u16 + d.note.is_some() as u16;
    let area = centered(f.area(), 70, 13 + extra);
    f.render_widget(Clear, area);
    let (title, colour) = if d.refund {
        ("REEMBOLSO REGISTRADO", Color::Yellow)
    } else if d.kind == 3 {
        ("ANTICIPO REGISTRADO", Color::Cyan)
    } else if d.pending.is_some() {
        ("FACTURA VALIDADA — SALDO PENDIENTE", Color::Cyan)
    } else {
        ("VENTA COMPLETADA", Color::Green)
    };
    let mut lines = vec![
        Line::from(Span::styled(title, Style::default().add_modifier(Modifier::BOLD).fg(colour))),
        Line::from(""),
        Line::from(format!("Factura: {}", d.reference)),
        Line::from(format!("{}: {}", if d.refund { "Reembolsado" } else { "Total" }, money(d.total))),
        Line::from(format!("Método:  {}", d.method)),
    ];
    if let Some(t) = d.tendered {
        lines.push(Line::from(format!("Recibido: {}   Cambio: {}", money(t), money(d.change))));
    }
    if let Some(bal) = d.pending {
        lines.push(Line::from(Span::styled(
            format!("Saldo pendiente: {} — se cobra con Alt+F5", money(bal)),
            Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        )));
    }
    if let Some(n) = &d.note {
        lines.push(Line::from(Span::styled(n.clone(), Style::default().fg(Color::Green))));
    }
    if let Some(m) = &d.print_msg {
        lines.push(Line::from(""));
        lines.push(Line::from(m.clone()));
    }
    lines.push(Line::from(""));
    lines.push(Line::from("Enter nueva venta · P imprimir · G guardar archivo · I resumen"));
    f.render_widget(Paragraph::new(lines).alignment(Alignment::Left).block(block("Pago aceptado")).wrap(Wrap { trim: true }), area);
}

/// Payment terms + due date, flagged in red (bold) when the date has passed.
fn due_line(terms: &str, due_ts: i64) -> Line<'static> {
    let terms = if terms.is_empty() { "—" } else { terms };
    let when = if due_ts > 0 { due_date(due_ts) } else { "—".to_string() };
    let mut spans = vec![Span::raw(format!("Condición: {terms}   Vence: {when}"))];
    match overdue_days(due_ts) {
        Some(d) if d > 0 => spans.push(Span::styled(
            format!("   ⚠ VENCIDA hace {d} día(s)"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )),
        Some(0) => spans.push(Span::styled("   ⚠ vence hoy", Style::default().fg(Color::Yellow))),
        _ => {}
    }
    Line::from(spans)
}

// ---------- reports ----------

fn radio_line(users: &[(i64, String)], sel: usize) -> Line<'static> {
    let mut spans = vec![Span::raw("Usuario: ")];
    let mut names = vec!["Todos".to_string()];
    names.extend(users.iter().map(|u| u.1.clone()));
    for (i, n) in names.iter().enumerate() {
        let on = i == sel;
        let st = if on { Style::default().bg(Color::Yellow).fg(Color::Black) } else { Style::default() };
        spans.push(Span::styled(format!(" ({}) {} ", if on { "●" } else { "○" }, n), st));
    }
    Line::from(spans)
}

fn amt(v: &Value, ptr: &str) -> String {
    money(v.pointer(ptr).map(num_of).unwrap_or(0.0))
}

fn draw_report(f: &mut Frame, app: &App, r: &ReportState) {
    let rows = Layout::vertical([Constraint::Length(4), Constraint::Min(6), Constraint::Length(1), Constraint::Length(1)]).split(f.area());
    let head = vec![
        Line::from(format!("Terminal {}   Rango: {}  →  {}", app.cfg.terminal, fmt_ts(r.from), fmt_ts(r.to))),
        radio_line(&r.users, r.sel),
    ];
    f.render_widget(Paragraph::new(head).block(block("Cierre de caja / reporte (F9)")), rows[0]);

    let mut lines: Vec<Line> = vec![];
    if let Some(c) = &r.cash {
        let exists = c.get("exists").and_then(|x| x.as_bool()).unwrap_or(false);
        if !exists {
            lines.push(Line::from(Span::styled("No existe control de caja para ese día en este terminal → pulse N para crearlo (apertura).", Style::default().fg(Color::Yellow))));
        } else {
            let open = vi(c, "status") == 0;
            lines.push(Line::from(vec![
                bold(format!("Control de caja {}  ", vs(c, "ref"))),
                Span::raw(format!("{}  apertura {}  ", if open { "ABIERTO (C cierra)" } else { "CERRADO" }, amt(c, "/opening"))),
            ]));
            lines.push(Line::from(format!(
                "  Esperado: efectivo {} · cheque {} · tarjeta {}     Contado: efectivo {} · cheque {} · tarjeta {}",
                amt(c, "/expected/cash"),
                amt(c, "/expected/cheque"),
                amt(c, "/expected/card"),
                amt(c, "/cash"),
                amt(c, "/cheque"),
                amt(c, "/card")
            )));
        }
        lines.push(Line::from(""));
    }
    if let Some(m) = &r.msg {
        lines.push(Line::from(Span::styled(m.clone(), Style::default().fg(Color::Red))));
    }
    if let Some(v) = &r.data {
        let n = |p: &str| v.pointer(p).map(num_of).unwrap_or(0.0) as i64;
        lines.push(bold("FACTURADO (por fecha de validación)".to_string()).into());
        lines.push(Line::from(format!("  Ventas ({}):                  {}", n("/summary/sales_count"), amt(v, "/summary/sales_total"))));
        lines.push(Line::from(format!("  Notas crédito ({}) (restan):  {}", n("/summary/creditnotes_count"), amt(v, "/summary/creditnotes_total"))));
        lines.push(Line::from(Span::styled(format!("  NETO FACTURADO:               {}", amt(v, "/summary/net")), Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow))));
        lines.push(Line::from(format!("  Anticipos recibidos ({}): {}   Anticipos aplicados: {}", n("/summary/deposits_count"), amt(v, "/summary/deposits_total"), amt(v, "/summary/credits_applied"))));
        lines.push(Line::from(""));
        lines.push(bold("PAGOS REGISTRADOS EN EL RANGO (incluye abonos a facturas anteriores)".to_string()).into());
        lines.push(Line::from(format!("  {:<22} {:>14} {:>14} {:>14}", "Método", "Cobrado", "Reembolsado", "Neto")));
        for p in v.get("payments").and_then(|x| x.as_array()).into_iter().flatten() {
            lines.push(Line::from(format!(
                "  {:<22} {:>14} {:>14} {:>14}",
                format!("{} [{}]", vs(p, "label"), vs(p, "code")).chars().take(22).collect::<String>(),
                money(vf(p, "collected")),
                money(vf(p, "refunded")),
                money(vf(p, "net"))
            )));
        }
        lines.push(Line::from(Span::styled(
            format!("  {:<22} {:>14} {:>14} {:>14}", "NETO EN CAJA", amt(v, "/summary/collected_total"), amt(v, "/summary/refunded_total"), amt(v, "/summary/cash_net")),
            Style::default().add_modifier(Modifier::BOLD).fg(Color::Yellow),
        )));
        lines.push(Line::from(""));
        lines.push(bold("POR USUARIO (quienes facturaron o cobraron)".to_string()).into());
        lines.push(Line::from(format!("  {:<20} {:>5} {:>13} {:>13} {:>13} {:>13}", "Usuario", "Fact.", "Ventas", "N.crédito", "Cobrado", "Reembolsado")));
        for u in v.get("by_user").and_then(|x| x.as_array()).into_iter().flatten() {
            lines.push(Line::from(format!(
                "  {:<20} {:>5} {:>13} {:>13} {:>13} {:>13}",
                vs(u, "name").chars().take(20).collect::<String>(),
                vi(u, "count"),
                money(vf(u, "sales")),
                money(vf(u, "creditnotes")),
                money(vf(u, "collected")),
                money(vf(u, "refunded"))
            )));
        }
        if lines.len() <= 3 && n("/summary/sales_count") == 0 {
            lines.push(Line::from("No hay ventas ni pagos en este rango."));
        }
    } else if r.msg.is_none() {
        lines.push(Line::from("Cargando…"));
    }
    f.render_widget(Paragraph::new(lines).block(block("Detalle")), rows[1]);
    shortcuts(f, rows[3], " ←/→ Usuario  R Rango  N Abrir caja  C Cerrar caja  U Actualizar  Esc Volver");
}

fn compact(v: f64) -> String {
    let a = v.abs();
    let s = if a >= 1_000_000.0 { format!("{:.1}M", a / 1_000_000.0) } else if a >= 1_000.0 { format!("{:.0}k", a / 1_000.0) } else { format!("{:.0}", a) };
    if v < 0.0 { format!("-{s}") } else { s }
}

fn draw_hourly(f: &mut Frame, app: &App, h: &HourlyState) {
    let rows = Layout::vertical([Constraint::Length(4), Constraint::Min(8), Constraint::Length(2), Constraint::Length(1)]).split(f.area());
    let head = vec![Line::from(format!("Terminal {}   Rango: {}  →  {}", app.cfg.terminal, fmt_ts(h.from), fmt_ts(h.to))), radio_line(&h.users, h.sel)];
    f.render_widget(Paragraph::new(head).block(block("Ventas por hora (F8)")), rows[0]);

    let uid = if h.sel == 0 || h.sel == usize::MAX { None } else { h.users.get(h.sel - 1).map(|u| u.0) };
    let events = if h.show_payments { &h.payments } else { &h.invoices };
    let (sums, counts) = hour_buckets(events, uid);
    let kind = if h.show_payments { "Pagos por hora (cobros − reembolsos)" } else { "Facturación por hora (ventas − notas crédito)" };

    // Only the hours that have events: no fixed window.
    let first = counts.iter().position(|c| *c > 0);
    let last = counts.iter().rposition(|c| *c > 0);
    match (first, last, &h.msg) {
        (_, _, Some(m)) => f.render_widget(Paragraph::new(m.clone()).style(Style::default().fg(Color::Red)).block(block(kind)), rows[1]),
        (Some(lo), Some(hi), None) => {
            let bars: Vec<Bar> = (lo..=hi)
                .map(|i| {
                    let v = sums[i];
                    Bar::default()
                        .label(Line::from(format!("{i:02}h")))
                        .value(v.max(0.0).round() as u64)
                        .text_value(compact(v))
                        .style(Style::default().fg(if v < 0.0 { Color::Red } else { ACCENT }))
                })
                .collect();
            let total: f64 = sums.iter().sum();
            let n: u32 = counts.iter().sum();
            let title = format!("{kind}  ·  total {}  ·  {} {}", money(total), n, if h.show_payments { "pagos" } else { "facturas" });
            let chart = BarChart::default().block(block(&title)).data(BarGroup::default().bars(&bars)).bar_width(6).bar_gap(1).value_style(Style::default().fg(Color::Black).bg(ACCENT));
            f.render_widget(chart, rows[1]);
        }
        _ => f.render_widget(Paragraph::new("No hay ventas ni pagos en este rango.").block(block(kind)), rows[1]),
    }
    let note = if h.truncated { "Aviso: hay más eventos de los que se muestran (rango muy grande)." } else { "Barras rojas: horas con neto negativo. Las horas se muestran en la zona horaria de este equipo." };
    f.render_widget(Paragraph::new(note), rows[2]);
    shortcuts(f, rows[3], " ←/→ Usuario  T Pagos/Facturación  PgUp/PgDn Día  R Rango  U Actualizar  Esc Volver");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use ratatui::backend::TestBackend;
    use chrono::TimeZone;
    use ratatui::Terminal;
    use serde_json::json;

    fn render(app: &App, w: u16, h: u16) {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
    }

    fn line(label: &str, price: f64) -> SaleLine {
        SaleLine {
            product: Product { id: 1, reference: "A1".into(), label: label.into(), price_ht: price, price_min_ht: 0.0, vat: 19.0, kind: 0, barcode: String::new(), description: String::new(), for_sale: true, stock: Some(4.0) },
            qty: 2.0,
            discount_pct: 0.0,
            discount_amt: 1000.0,
            keep_separate: false,
        }
    }

    #[test]
    fn every_screen_and_modal_renders_without_panicking_at_several_sizes() {
        for (w, h) in [(120, 40), (80, 24), (40, 12)] {
            let mut app = App::new();
            render(&app, w, h); // first-run settings or login
            app.screen = Screen::Login(LoginForm { user: "ana".into(), pass: "abc".into(), idx: 1, msg: Some(("x".into(), true)) });
            render(&app, w, h);
            app.screen = Screen::Sale;
            app.lines = vec![line("Aceite", 10000.0), line("Un producto con un nombre bastante largo para recortar", 500.0)];
            app.credits = vec![Credit { id: 3, amount_ttc: 5000.0, reference: "AC1".into(), description: "d".into() }];
            render(&app, w, h);
            app.focus = Focus::Lines;
            render(&app, w, h);
            let items = vec![Product { stock: None, ..app.lines[0].product.clone() }, app.lines[1].product.clone()];
            let modals = vec![
                Modal::Help,
                Modal::Menu(2),
                Modal::AdvanceMenu(1),
                Modal::AdvanceTerms {
                    form: Box::new(Form::new(FormKind::NewAdvance, "t", "hint", &[("Monto recibido (cuota inicial)", "4000".into(), true)])),
                    items: vec![PayTerm { id: 0, label: "Sin condición".into(), days: 0 }, PayTerm { id: 2, label: "30 jours".into(), days: 30 }],
                    sel: 1,
                    total: 10000.0,
                    initial: 4000.0,
                    concept: "c".into(),
                },
                Modal::Results { items, sel: 1 },
                Modal::Credits { items: vec![Credit { id: 3, amount_ttc: 5000.0, reference: "AC1".into(), description: "d".into() }], sel: 0 },
                Modal::Drafts { items: vec![Draft { id: 1, reference: "(PROV1)".into(), customer_id: 5, total: 100.0, due_ts: 1792972773 }], sel: 0, kind: DraftKind::CreditSource },
                Modal::Form(Form::new(FormKind::Line, "t", "hint", &[("Cantidad", "2".into(), true), ("Descuento", String::new(), true)])),
                Modal::Invoice(InvoiceView {
                    id: 1,
                    reference: "FA1".into(),
                    kind: 0,
                    status: 1,
                    paye: false,
                    customer: "Cliente".into(),
                    date: "2026-10-25 18:30".into(),
                    total: 100.0,
                    paid: 40.0,
                    remain: 60.0,
                    terms: "Contado".into(),
                    due_ts: 1792972773,
                    lines: (0..14).map(|i| (format!("Producto {i}"), 1.0, 10.0)).collect(),
                    payments: vec![("CB".into(), 40.0, "2026-10-25".into())],
                    scroll: 3,
                    readonly: false,
                }),
                Modal::Confirm(ConfirmKind::OpenCash),
                Modal::Customer { query: "a".into(), items: vec![], sel: 0, dirty: true, new_name: None },
                Modal::Consult { input: "x".into(), result: vec!["r".into()] },
                Modal::Preview,
                Modal::CreditNote(CreditNoteDlg {
                    invoice_id: 1,
                    reference: "FA1".into(),
                    socid: 5,
                    lines: vec![CnLine { line_id: 1, fk_product: 1, label: "x".into(), desc: String::new(), qty_max: 2.0, qty: 2.0, selected: true, subprice: 10.0, vat: 19.0, remise: 0.0, kind: 0 }],
                    sel: 0,
                    dest: NcDest::Total,
                }),
            ];
            for m in modals {
                app.modal = m;
                render(&app, w, h);
            }
            app.modal = Modal::None;
            let methods = vec![PayMethod { id: 4, label: "Cash/Caja".into(), bank_id: 1, bank_label: "Caja".into(), cash: true }];
            app.screen = Screen::Payment(Payment { invoice_id: 1, total: 100.0, credits: 20.0, remain: 100.0, methods, sel: 0, stage: PayStage::Amount, tender: "50".into(), reference: String::new(), validated: false, from_sale: true, made: vec![("Cash".into(), 30.0)], note: Some("n".into()), error: Some("e".into()), socid: 5, customer: "Cliente 5".into(), credit: 100000.0, terms: vec![PayTerm { id: 0, label: "Sin condición".into(), days: 0 }, PayTerm { id: 2, label: "30 jours".into(), days: 30 }], term_sel: 1, discounts: vec![Credit { id: 8, amount_ttc: 100000.0, reference: "NC-0008".into(), description: "(CREDIT_NOTE)".into() }], disc_sel: 0, disc_amount: "10000.00".into(), disc_pick: None, refund: false, condition: "Contado".into(), term_id: 1, due_ts: 1792972773, kind: 0 });
            render(&app, w, h);
            for st in [PayStage::Choose, PayStage::ConfirmFull, PayStage::ConfirmLeave, PayStage::NoPayTerms, PayStage::NoPayConfirm, PayStage::DiscountPick, PayStage::DiscountAmount] {
                if let Screen::Payment(p) = &mut app.screen {
                    p.stage = st;
                }
                render(&app, w, h);
            }
            app.screen = Screen::Done(Done { invoice_id: 1, reference: "FA1".into(), total: 100.0, tendered: Some(200.0), change: 100.0, method: "Cash".into(), refund: false, kind: 0, pending: None, note: None, print_msg: Some("ok".into()), doc: None });
            render(&app, w, h);
            let data = json!({
                "users": [{"id": 2, "name": "Ana"}],
                "summary": {"sales_count": 3, "sales_total": 300.0, "creditnotes_count": 1, "creditnotes_total": 50.0, "net": 250.0, "collected_total": 300.0, "refunded_total": 50.0, "cash_net": 250.0},
                "payments": [{"code": "LIQ", "label": "Cash", "collected": 300.0, "refunded": 50.0, "net": 250.0}],
                "by_user": [{"id": 2, "name": "Ana", "count": 4, "sales": 300.0, "creditnotes": -50.0, "net": 250.0}],
                "series": {"all": vec![0.0; 24], "2": (0..24).map(|i| if i == 10 { -5.0 } else { i as f64 * 1000.0 }).collect::<Vec<f64>>()},
                "counts": {"all": vec![0; 24], "2": vec![1; 24]}
            });
            app.screen = Screen::Report(crate::flows::ReportState { from: 1_700_000_000, to: 1_700_086_399, users: vec![(2, "Ana".into())], sel: 1, data: Some(data.clone()), cash: Some(json!({"exists": true, "id": 1, "status": 0, "ref": "CC1", "opening": 100.0, "expected": {"cash": 1.0}})), msg: None });
            render(&app, w, h);
            let ev = |h: u32, uid: i64, amount: f64| crate::flows::HEvent { ts: chrono::Local.with_ymd_and_hms(2026, 10, 25, h, 30, 0).unwrap().timestamp(), uid, amount };
            let st = crate::flows::HourlyState {
                from: 1_700_000_000,
                to: 1_700_086_399,
                users: vec![(2, "Ana".into())],
                sel: 1,
                payments: vec![ev(18, 2, 20000.0), ev(19, 2, -5000.0), ev(19, 1, 1000.0)],
                invoices: vec![],
                show_payments: true,
                msg: None,
                truncated: false,
            };
            app.screen = Screen::Hourly(st);
            render(&app, w, h);
            if let Screen::Hourly(s) = &mut app.screen {
                s.show_payments = false; // no invoices: shows the empty message
            }
            render(&app, w, h);
        }
    }
}
