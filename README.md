# takepos-tui

Terminal (ratatui) point of sale for Dolibarr v21+, keyboard-first, on top of the Dolibarr REST API.

> **The `takeposext` module is required.** Install `module_takeposext-1.0.0.zip` (in this repository) in
> Dolibarr before using the app: unzip it into `htdocs/custom/` (so `htdocs/custom/takeposext/` exists),
> then open *Home → Setup → Modules/Applications* and enable **TakeposExt**. Enable the REST API too
> (*Setup → Modules/Applications → API/Web services*) and log in with a user that has a Dolibarr API key.
> The module depends on **TakePOS**, **Invoices** and **API/Web services**; without it the app cannot open
> a session (every `/takeposext/...` call answers 404) and gives no sales, printing, cash control or reports.

The zip is rebuilt from the module folder with `dev/package_module.py <path of the module>`
(e.g. `/data/var/www/html/napo/custom/takeposext`): it reads the version from the descriptor
`core/modules/modTakeposext.class.php`, writes `module_takeposext-<version>.zip` next to the repo and
deletes any other `module_*.zip` already packaged there.

## Build / run / test
    cargo run --release
    cargo test                                   # unit + render tests
    python3 tests/mock_dolibarr.py 18099 &       # mock Dolibarr for the end-to-end tests
    TAKEPOS_MOCK=http://127.0.0.1:18099 cargo test -- --test-threads=1

## Login and configuration
- Every cashier logs in with **user and password** (`POST /login` with `reset=0`, so the user's token is
  never regenerated). The password is wiped right after the request and never stored; the returned API
  token lives only in memory for the session. No user is preselected. F2 changes user.
- Password login refuses plain `http://` (except localhost): use `https://`. Dolibarr's own swagger
  discourages this endpoint because the password is exposed; that is the trade-off of this login mode.
- `config.toml` holds only non-secret settings. **Only a user with `admin=1`** can open the settings
  (Alt+O → Configuración); anyone else gets a message. The first run (no config file) opens the settings
  once so the server can be defined.
- Settings: base URL, entity, terminal number, decimal precision, discount rounding step (default 100),
  advances mode (`line` | `payment`), auto print, optional default customer / warehouse.
- **Ctrl+T "Probar servidor"**: with a session it calls `/status` using that session and reports whether
  `takeposext` is installed. Without a session (first run) Dolibarr answers 401/403 because no token is
  supplied; that still proves the server and API path are reachable and is reported as such.
- Token in the `DOLAPIKEY` header, entity in `DOLAPIENTITY`.

## Keys
| Key | Action | API |
|---|---|---|
| Enter (lookup) | barcode → ref → thirdparty barcode → text search (ref/label/barcode), stock shown as `📦 n` | `/products/barcode`, `/products/ref`, `/thirdparties/barcode`, `/products?includestockdata=1` |
| Enter on a line | quantity + **monetary discount** (tax incl., rounded to the step, never below the product's minimum price) | `/takeposext/invoices/{id}/lines/{lid}/discount` (TTC base, exact) |
| F2 | change user | — |
| F3 | credit note: all lines pre-selected, pick quantities, then **T** refund it all (default), **P** refund it in parts through the normal payment screen, **Esc** leave without creating it | `POST /invoices` type 2 + `fk_facture_source`, `validate`, `paymentsdistributed` |
| F4 / F5 | freeze / resume (drafts of this terminal) | `/invoices` drafts |
| F6 | customer (Ctrl+N creates) | `/thirdparties` |
| F7 | **search any POS invoice** by reference, customer and date range, open it (lines, totals, payment terms, due date, payments) and act on it: P pay/refund (credit notes included, in parts), N credit note (standard invoice or advance), Enter load a draft as the sale, I print, G save PDF | `/invoices?sqlfilters=…`, `/invoices/{id}`, `/invoices/{id}/payments` |
| F8 | **payments per hour** (T switches to invoiced amounts), bar chart, radio: everyone / each user (current user by default); only hours with events, bucketed in this computer's timezone | `/takeposext/cashhourly` (raw events) |
| F9 | closing report by time range and by user (only users who invoiced); N opens cash control, C closes it | `/takeposext/cashreport`, `/takeposext/cashcontrol` |
| F12 | totalize → payment (partial payments stack) → receipt printed by the backend | `validate`, `/invoices/paymentsdistributed`, `/takeposext/invoices/{id}/print` |
| Alt+F5 | pending invoices of this terminal (`paye=0`): pay or add a partial payment; each row shows its due-date badge (`VENCIDA 5d`, `vence hoy`, `en 3d`) | `/invoices?status=unpaid` |
| Alt+F6 | advances: apply available, create new (deposit invoice, cash, credit), remove | `fixedamountdiscounts`, `usediscount`, `usecreditnote`, `markAsCreditAvailable` |
| Alt+F2 / Alt+F3 / Alt+F12 / Alt+O | consult with stock / pre-liquidation / cancel sale / menu | — |

Alt+Fn is swallowed by some terminals: everything is also in the Alt+O menu.

## Payment terms and due dates
Every invoice view shows the payment terms (`cond_reglement_doc`, e.g. *Réglement à 60 jours fin de mois*)
and the due date (`date_lim_reglement`). Once the date has passed the line is red and bold
(`⚠ VENCIDA hace N día(s)`, `⚠ vence hoy`), and the pending-invoice and search lists carry the same
badge so an overdue customer is visible before opening anything.

## Credit notes and advances
A credit note follows the normal invoice cycle:
- **T / Enter — total** (default): one refund of the whole note, in cash, right after validating it.
- **P — partial**: the note is validated and the payment screen opens in refund mode; refunds stack
  until the note is closed, exactly like a sale. It can be continued later with `P` on the note.
- **Esc — leave**: nothing is created.

The amount typed is a magnitude; Dolibarr books `type = 2` payments negative itself and refuses
more than the note's remainder. An advance (deposit invoice, type 3) cannot take a payment once it
is paid, so it is refunded through the same cycle: `N` on the advance creates its credit note and
then T/P decide whether the money goes back at once or in parts.

## Payments
- The methods and the account each one pays into come from the terminal
  (`GET /takeposext/terminals/{id}/bankaccounts`): they are listed as `payment_label/bank_account_label`
  and only the ones the terminal has paired with an account are offered. Nothing is fixed in the
  configuration, so a transfer can never fall back to the cash desk (Dolibarr rejects that with
  "a cash desk only takes cash"): fix the pairing in TakePOS → Terminal and log in again.
- Pick a method, then type the amount received. Less than the balance is a **partial payment** (abono): it
  is registered, the balance drops and you stay on the payment screen to add another one, with the same or
  another method (cash, card, transfer...). Payments stack until the balance is 0.
- **Empty amount** = the whole balance, after a confirmation dialog (S/N).
- **I — resumen de la factura.** Opens the same invoice view as F7 (lines, totals, payments, terms and
  due date) on top of the payment screen, with `I imprimir` / `G guardar PDF`. There the invoice actions
  are locked (a note says so): `Esc` returns to the payment screen with the partial payments already
  registered, so the charge in progress can never be lost from that view.
- It works on every payment screen: a sale being paid (type 0), an open invoice or an advance with a
  balance (type 3, from Alt+F5) and a credit note being refunded (type 2, shown as *POR REEMBOLSAR*).
  After a partial payment the screen says so in the note (*I: resumen e impresión*).
- The done screen (payment completed, validated without payment, advance created) keeps the same view
  on `I`, plus `P imprimir` and `G guardar archivo`.
- Cash may exceed the balance (change is shown); any other method cannot.
- After the first payment the invoice is validated. Esc then asks to leave it **pending**; it can be paid
  later with Alt+F5 (invoices of this terminal with `paye = 0`), also partially.
- Partial and full payments use `POST /invoices/paymentsdistributed` (`arrayofamounts`); the balance shown is
  always re-read from the server (`remaintopay`), so what the server really took is what is displayed.
- Credit-note refunds use the same `POST /invoices/paymentsdistributed`, with the note's `remaintopay` **negative**
  (the note total is negative, so the refund is a negative payment: `totalpaid = -total`, `remaintopay = 0`).
  Verified against a real instance. The refund does not change the source invoice. Reports show refunds and
  credit notes as positive magnitudes in their own columns.
- **V — validar sin cobrar (diferido).** With the payment screen open, V validates the invoice without
  registering any payment and leaves the balance pending for Alt+F5, with the term set through
  `PUT /takeposext/invoices/{id}/paymentterms`. The choice of term depends on the invoice:
  - It already carries one (`cond_reglement_id`, copied from the thirdparty when the draft was created):
    the list is skipped and only the confirmation is shown, with that term marked. `Esc/N` goes back to the
    list to change it.
  - It has none: the list (`setup/dictionary/payment_terms`, plus "sin condición" = 0) is shown first.
  - The invoice is **already validated** (an open invoice from Alt+F5, or a credit note): V never validates
    again — the hint there reads *V condición de pago* and only the term changes. A credit note, which has
    no terms, keeps D for its credits.
  After the confirmation the app opens the same done dialog as a payment, so the ticket can be printed
  (`P`) or saved (`G`); the dialog shows the pending balance.
- **D — aplicar descuento (anticipo o nota crédito).** D lists the thirdparty's fixed-amount credits
  (`fixedamountdiscounts`, the same ones as Alt+F6). It preloads the **smaller of the credit and the balance**
  (never more than the invoice owes) and lets you lower it, never raise it. If you apply less than the whole
  credit, the credit is split first (`POST /takeposext/discounts/{id}/split`) and the rest stays available:
  the answer carries the part to apply (`id`) and the remainder (`remaining_id`).
- How it enters follows `advance_mode`, the same as the advances of Alt+F6:
  - `line`: negative line of the draft (`usediscount`); the invoice total drops. No validation needed.
  - `payment`: payment of the validated invoice (`usecreditnote`); the total stays and the balance drops. If the
    invoice is still a draft it is validated first (same warehouse rule as paying), then the credit is applied.
  - A validated invoice cannot take a line, so in `line` mode it still goes the payment way.
- In both cases the credit is split first when only a part is applied, and the balance is re-read from the server;
  you stay on the payment screen to collect the rest.
- The credit available to the thirdparty (`absolute_creditnote`) is shown in the sale header and on the payment
  screen.

## Reports
- F9 closing report: *invoiced* (by validation date: sales, credit notes, advances) and *payments registered in
  the range* (by payment creation time, so payments to older invoices count), per method with
  collected / refunded / net, and per user (who invoiced or collected).
- F8 hourly chart: payments per hour by default (T = invoiced). Hours come from the raw timestamps converted
  to this computer's timezone, so the server timezone cannot shift the bars. If there is nothing it says so.

## Advances (anticipos)
`advance_mode = line`: the credit becomes an extra negative line of the draft (`usediscount`).
`advance_mode = payment`: the invoice keeps its full total and the credit is applied as a payment after
validation (`usecreditnote`); the remaining amount is paid with the chosen method. Credits belong to a
thirdparty, so changing the customer removes them. A customer is required, and the terminal's default
thirdparty counts: if the terminal brings one, Alt+F6 works without picking a customer first.

Creating one (`Alt+F6` → `2`) asks for the **amount received (initial installment)**, the **total of the
advance** (empty = the amount received) and an optional concept; then it shows the **payment terms**
(`setup/dictionary/payment_terms`, with *contado* preselected) and `Enter` creates it — `Esc` goes back
to the form with its values intact. The term travels with the invoice at creation
(`cond_reglement_id`), so the due date (`date_lim_reglement`) and the badge in `Alt+F5` follow it.

The deposit invoice is created for the total and only the initial installment is collected; the balance
stays pending, shows up in `Alt+F5` (`type 3` invoices included) and can be paid later, in parts. When
the balance is settled the advance is marked as available credit (`markAsCreditAvailable`), and `V` in
its payment screen changes its term, like any open invoice. Creating the advance ends on the receipt
(*ANTICIPO REGISTRADO*: total, amount received, term and pending balance) with `P imprimir`,
`G guardar archivo` and `I` for the summary.

## Cash control
When the backend is available and no cash control exists for today's date/terminal, the app suggests
creating it right after login (opening amount). The closing report includes sales, credit notes, advances
received, advances applied, payments by method and per-user totals.

## Tested here
- 8 unit tests (money format, es-CO parsing, discount math, multiprices, terminal JSON, credit note
  total, hourly buckets, due-date badges).
- 2 live tests (all GET endpoints, and a real ticket print) that run only with credentials in the
  environment: `TAKEPOS_KEY` or `TAKEPOS_USER` + `TAKEPOS_PASS` (plus `TAKEPOS_URL`). Without them they
  are skipped, so `cargo test` stays offline.
- 13 end-to-end tests that drive the real `App` with key events against a mock Dolibarr over HTTP:
  login → scan → minimum-price refusal → exact discount → card payment → print; advance as line;
  advance as payment; advance with an initial installment, pending balance paid later and turned into
  credit; validate without payment with terms (skipped when the invoice already has one) and the print
  dialog; an open invoice whose V only changes the term, never validating twice; credit note refunded
  whole and in parts; password login; settings server test; stacked partial payments; pending invoice
  paid with cash change.
- 1 render test of every screen and modal at 120x40, 80x24 and 40x12.
- Not tested against a real Dolibarr/TakePOS install: see VERIFY below.

## VERIFY on your server
0. `POST /invoices/paymentsdistributed` accepts partial amounts as the swagger says (the client re-reads the balance and warns if the server took a different amount).
1. Real JSON of `GET /invoices/{id}` and `/products/{id}` (the fields read are in `src/api.rs`).
2. `usediscount` / `usecreditnote` when the credit is larger than the invoice (the client blocks it).
3. Deposit flow pays the deposit before `markAsCreditAvailable` (your scripts convert without paying).
4. Credit-note refund uses the cash method and its bank account; a refund by other methods is not offered.
5. Stock moves on validation only if the server decrements on invoice (`STOCK_CALCULATE_ON_BILL`).
6. Already-credited quantities are not tracked: crediting the same invoice twice is possible.
