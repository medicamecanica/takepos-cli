import json, re, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
def fresh():
    return {"inv": {}, "next": 100, "line": 500, "pay": [], "log": [], "discseq": 900,
            "disc": {"5": [{"rowid": "3", "amount_ttc": "5000", "ref": "AC2610-0001", "description": "(DEPOSIT)"},
                           {"rowid": "8", "amount_ttc": "100000", "ref": "NC-0008", "description": "(CREDIT_NOTE)"}],
                     "7": [{"rowid": "3", "amount_ttc": "5000", "ref": "AC2610-0001", "description": "(DEPOSIT)"}]}}


# One server for the whole suite: each test starts with POST /__reset so the credits and
# invoices it consumes do not leak into the next one.
S = fresh()


def disc_find(did):
    for lst in S["disc"].values():
        for d in lst:
            if d["rowid"] == str(did):
                return d
    return None
PRODUCT = {"id": "11", "ref": "A1", "label": "Aceite 1L", "price": "10000", "price_min": "9000", "tva_tx": "19", "type": "0", "status": "1", "barcode": "7701", "stock_reel": "4"}
def total(inv):
    t = 0
    for l in inv["lines"]:
        t += float(l["subprice"]) * float(l["qty"]) * (1 - float(l.get("remise_percent", 0)) / 100) * (1 + float(l["tva_tx"]) / 100)
    inv["total_ttc"] = str(round(t, 2)); paid = sum(p["amount"] for p in inv["payments"])
    inv["remaintopay"] = str(round(t - paid, 2)); inv["paye"] = "1" if abs(t - paid) < 0.01 and inv["status"] >= 1 else "0"
TERMS = {"0": "Contado", "1": "Due Upon Receipt", "2": "30 jours"}
def view(inv):
    v = {k: inv[k] for k in ("id", "ref", "type", "socid", "status", "total_ttc", "remaintopay", "paye", "lines")}
    # Dolibarr copies the thirdparty's payment term into the invoice; a draft created by the
    # terminal comes with one, so the app can skip the term list.
    cid = str(inv.get("cond_reglement_id", 0))
    v["cond_reglement_id"] = cid
    v["cond_reglement_doc"] = TERMS.get(cid, "Contado")
    v["date_lim_reglement"] = 1792972773 + 15 * 86400
    v["totalpaid"] = sum(p["amount"] for p in inv["payments"]); v["date_creation"] = 1792972773; return v
class H(BaseHTTPRequestHandler):
    def log_message(self, *a): pass
    def reply(self, code, obj):
        b = json.dumps(obj).encode(); self.send_response(code); self.send_header("Content-Type", "application/json"); self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b)
    def handle_any(self, method):
        path = self.path.split("?")[0]; n = int(self.headers.get("Content-Length") or 0); body = json.loads(self.rfile.read(n) or "null") if n else None
        if path == "/__reset":
            global S
            S = fresh(); S["log"] = []
            return self.reply(200, {"ok": True})
        if path == "/login" and method == "POST":
            ok = body and body.get("login") == "ana" and body.get("password") == "secret" and body.get("reset") == 0
            return self.reply(200, {"success": {"code": 200, "token": "tok", "entity": "1"}}) if ok else self.reply(403, {"error": {"code": 403, "message": "Access denied"}})
        if self.headers.get("DOLAPIKEY") != "tok": return self.reply(401, {"error": {"message": "Unauthorized"}})
        S["log"].append(f"{method} {path}")
        if path == "/__log": return self.reply(200, S["log"])
        if path == "/status": return self.reply(200, {"success": {"code": 200, "dolibarr_version": "22.0.0"}})
        if path == "/users/info": return self.reply(200, {"id": "2", "login": "ana", "firstname": "Ana", "lastname": "Lopez", "admin": "0"})
        if path == "/takeposext/terminals": return self.reply(200, {"terminals": [{"id": "1", "name": "Caja 1", "thirdparty_id": 5, "warehouse_id": 1, "no_decrease_stock": False, "bank_accounts": {"LIQ": 1, "CB": 2}, "options": {"group_same_product": True, "qty_in_stock": True}}]})
        if path == "/takeposext/cashcontrol": return self.reply(200, {"exists": True, "id": 1, "status": 0})
        m = re.match(r"/thirdparties/(\d+)$", path)
        if m: return self.reply(200, {"id": m[1], "name": "Cliente " + m[1], "remise_percent": "0", "price_level": "1",
                                      "absolute_creditnote": "100000" if m[1] == "5" else "0"})
        if path == "/setup/dictionary/payment_terms":
            return self.reply(200, [{"id": "1", "code": "RECEP", "label": "Due Upon Receipt", "nbjour": "1"},
                                    {"id": "2", "code": "30D", "label": "30 jours", "nbjour": "30"}])
        if path.startswith("/thirdparties/barcode/") or path.startswith("/products/ref/"): return self.reply(404, {"error": {"message": "nf"}})
        if path == "/products/barcode/7701": return self.reply(200, PRODUCT)
        if path.startswith("/products/barcode/"): return self.reply(404, {"error": {"message": "nf"}})
        m = re.match(r"/products/(\d+)$", path)
        if m: return self.reply(200, PRODUCT)
        if path == "/products": return self.reply(200, [PRODUCT])
        m = re.match(r"/thirdparties/(\d+)/fixedamountdiscounts$", path)
        if m: return self.reply(200, S["disc"].get(m[1], [{"rowid": "3", "amount_ttc": "5000", "ref": "AC2610-0001", "description": "(DEPOSIT)"}]))
        m = re.match(r"/takeposext/discounts/(\d+)/split$", path)
        if m and method == "POST":
            d = disc_find(m[1])
            if d is None: return self.reply(404, {"error": {"message": "nf"}})
            part = round(float(body["amount"]), 2); rest = round(float(d["amount_ttc"]) - part, 2)
            S["discseq"] += 1
            original = d["rowid"]
            lst = next(l for l in S["disc"].values() if d in l)
            d["amount_ttc"] = f"{rest:.2f}"  # the original keeps the remainder (remaining_id)
            lst.append({"rowid": str(S["discseq"]), "amount_ttc": f"{part:.2f}", "ref": d["ref"] + "-S", "description": d["description"]})
            # shape of the real answer: the part to apply is `id`, the rest is `remaining_id`
            return self.reply(200, {"id": S["discseq"], "amount_ttc": part, "remaining_id": int(original),
                                    "remaining_amount_ttc": rest, "original_id": int(original), "discount_type": 0})
        m = re.match(r"/takeposext/invoices/(\d+)/paymentterms$", path)
        if m and method == "PUT":
            inv = S["inv"].get(int(m[1]))
            if inv is None: return self.reply(404, {"error": {"message": "nf"}})
            inv["paymentterms"] = body.get("cond_reglement_id")
            inv["cond_reglement_id"] = str(body.get("cond_reglement_id") or 0)
            return self.reply(200, {"success": 1})
        if path == "/invoices" and method == "POST":
            S["next"] += 1; i = S["next"]; S["inv"][i] = {"id": str(i), "ref": f"(PROV{i})", "type": str(body.get("type", 0)), "socid": str(body["socid"]), "status": 0, "lines": [], "payments": [], "cond_reglement_id": str(body.get("cond_reglement_id", 1)), "body": body}
            total(S["inv"][i]); return self.reply(200, i)
        if path == "/invoices" and method == "GET":
            st = re.search(r"status=(\w+)", self.path); st = st[1] if st else None
            from urllib.parse import unquote
            rm = re.search(r"t\.ref:like:'%(.*?)%'", unquote(self.path))
            def ok(v):
                total(v)
                if st is None: return (not rm) or rm[1] in v["ref"]
                if st == "nodrafts": return v["status"] >= 1 and v["type"] == "0"
                if st == "unpaid": return v["status"] >= 1 and v["paye"] == "0" and v["type"] in ("0", "3")
                return v["status"] == 0
            return self.reply(200, [view(v) for v in S["inv"].values() if ok(v)][::-1])
        m = re.match(r"/invoices/ref/(.+)$", path)
        if m:
            f = [v for v in S["inv"].values() if v["ref"] == m[1]]
            if not f: return self.reply(404, {"error": {"message": "nf"}})
            total(f[0]); return self.reply(200, view(f[0]))
        if path == "/invoices/paymentsdistributed" and method == "POST":
            for k, v in body["arrayofamounts"].items():
                inv = S["inv"][int(k)]; total(inv); amount = float(v["amount"])
                # Dolibarr books a credit note (type 2) payment negative, whatever the sign sent,
                # and refuses more than the remainder in absolute value.
                if inv.get("type") == "2": amount = -abs(amount)
                if abs(amount) > abs(float(inv["remaintopay"])) + 0.01: return self.reply(400, {"error": {"message": "amount higher than remain"}})
                inv["payments"].append({"amount": amount, "body": body}); total(inv)
            return self.reply(200, 1)
        m = re.match(r"/invoices/(\d+)(/.*)?$", path)
        if m:
            i = int(m[1]); sub = m[2] or ""; inv = S["inv"].get(i)
            if inv is None: return self.reply(404, {"error": {"message": "nf"}})
            if sub == "" and method == "GET": total(inv); return self.reply(200, view(inv))
            if sub == "" and method == "DELETE": del S["inv"][i]; return self.reply(200, {"success": True})
            if sub == "/payments" and method == "GET": return self.reply(200, [{"amount": p["amount"], "type": "CB", "date": "2026-10-25"} for p in inv["payments"]])
            if sub == "/lines": 
                S["line"] += 1; l = {"id": str(S["line"]), "fk_product": str(body.get("fk_product", 0)), "desc": body.get("desc", ""), "qty": str(body["qty"]), "subprice": str(body["subprice"]), "tva_tx": str(body["tva_tx"]), "remise_percent": str(body.get("remise_percent", 0)), "product_type": "0", "product_ref": "A1", "product_label": "Aceite 1L", "fk_remise_except": "0"}
                inv["lines"].append(l); total(inv); return self.reply(200, S["line"])
            if sub == "/validate": inv["status"] = 1; inv["ref"] = f"FA2610-{i:04d}"; return self.reply(200, inv["ref"])
            if sub == "/payments": 
                total(inv); inv["payments"].append({"amount": float(inv["remaintopay"]), "body": body}); total(inv); return self.reply(200, 1)
            if sub == "/markAsCreditAvailable" or sub == "/settopaid": return self.reply(200, 1)
            m3 = re.match(r"/usecreditnote/(\d+)$", sub)
            if m3:
                d = disc_find(m3[1]); amt = float(d["amount_ttc"]) if d else 5000.0
                inv["payments"].append({"amount": amt, "body": {}}); total(inv)
                for lst in S["disc"].values():  # a credit can only be used once
                    if d in lst: lst.remove(d)
                return self.reply(200, 1)
            m2 = re.match(r"/usediscount/(\d+)$", sub)
            if m2:
                d = disc_find(m2[1]); amt = d["amount_ttc"] if d else "5000"
                S["line"] += 1; inv["lines"].append({"id": str(S["line"]), "fk_product": "0", "desc": "Anticipo " + (d["ref"] if d else ""), "qty": "1", "subprice": f"-{amt}", "tva_tx": "0", "remise_percent": "0", "fk_remise_except": m2[1], "product_type": "0"}); total(inv)
                for lst in S["disc"].values():  # a credit can only be used once
                    if d in lst: lst.remove(d)
                return self.reply(200, S["line"])
        m = re.match(r"/takeposext/invoices/(\d+)/lines/(\d+)/discount$", path)
        if m:
            inv = S["inv"][int(m[1])]; l = [x for x in inv["lines"] if x["id"] == m[2]][0]
            gross = float(l["subprice"]) * (1 + float(l["tva_tx"]) / 100) * float(l["qty"]); l["remise_percent"] = str(body["amount"] * 100 / gross); total(inv); return self.reply(200, {"line_id": int(m[2])})
        m = re.match(r"/takeposext/invoices/(\d+)/print$", path)
        if m: return self.reply(200, {"printed": True, "printer_name": "EPSON TM", "document": {"filename": "FA.pdf", "base64": "JVBERi0="}})
        if path == "/setup/dictionary/payment_types": return self.reply(200, [{"id": "4", "code": "LIQ", "label": "Cash"}, {"id": "6", "code": "CB", "label": "Card"}, {"id": "9", "code": "VIR", "label": "Transfer"}])
        # Payment types paired with the account that receives them (takeposext endpoint). VIR is not
        # configured in the terminal (bank_account_id 0), so the app must not offer it.
        if path == "/takeposext/terminals/1/bankaccounts":
            return self.reply(200, {"terminal_id": 1, "terminal_name": "Caja 1", "payments": [
                {"payment_code": "LIQ", "payment_label": "Cash", "payment_type": 2, "bank_account_id": 1, "bank_account_ref": "caja", "bank_account_label": "Caja", "bank_account_type": 2, "configured": True, "exists": True},
                {"payment_code": "CB", "payment_label": "Card", "payment_type": 2, "bank_account_id": 2, "bank_account_ref": "banco", "bank_account_label": "Banco", "bank_account_type": 1, "configured": True, "exists": True},
                {"payment_code": "VIR", "payment_label": "Transfer", "payment_type": 2, "bank_account_id": 0, "bank_account_ref": None, "bank_account_label": None, "bank_account_type": None, "configured": False, "exists": None},
            ], "sumup_bank_account_id": 0, "stripe_reader_id": ""})
        if path == "/bankaccounts": return self.reply(200, [{"id": "1", "label": "Caja"}, {"id": "2", "label": "Banco"}])
        return self.reply(404, {"error": {"message": "unknown " + path}})
    def do_GET(self): self.handle_any("GET")
    def do_POST(self): self.handle_any("POST")
    def do_PUT(self): self.handle_any("PUT")
    def do_DELETE(self): self.handle_any("DELETE")
HTTPServer(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
