use super::*;
use crate::exact::PurchaseResource;
use crate::financial::ExactDate;
use crate::mcp::approval::{Decision, Round};
use crate::purchase_documents::GetPurchaseDocument;
use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::{CallToolResponse, CallToolResult};

fn load(root: &Path, id: &str) -> Result<(PathBuf, Value, Preview)> {
    hex_id(id)?;
    let folder = root.join(id);
    check_private(&folder)?;
    let review = read_json(&folder.join("preview.json"))?;
    ensure!(
        review["version"] == 1
            && sha(&serde_json::to_vec(&review)?) == id
            && review["checks"]["status"] == "review_required",
        "Invalid or changed purchase preview"
    );
    let input = serde_json::from_value(review["input"].clone())?;
    Ok((folder, review, input))
}
fn approval_time_left(review: &Value, now: u64) -> Result<Duration> {
    let expires_at = review["expires_at"].as_u64().context("Missing expiry")?;
    ensure!(now < expires_at, "Purchase preview expired; review again");
    Ok(Duration::from_secs(expires_at - now))
}
fn unchanged(old: &Value, fresh: &Value) -> Result<()> {
    ensure!(
        fresh["status"] == "review_required",
        "New booking blockers; stop and inspect the operation"
    );
    for key in [
        "administration",
        "selected_gl_accounts",
        "selected_vat_codes",
        "selected_cost_centers",
        "selected_cost_units",
        "selected_payment_conditions",
        "currency_evidence",
        "default_currency",
        "warnings",
        "amount_reconciliation",
        "line_evidence",
    ] {
        ensure!(old[key] == fresh[key], "Purchase evidence changed: {key}");
    }
    ensure!(
        old["duplicate_assessment"]["candidates"] == fresh["duplicate_assessment"]["candidates"],
        "Duplicate candidates changed; review again"
    );
    let journal = |v: &Value| {
        let mut j = v["journal_period_evidence"].clone();
        j["retrieved_at"] = Value::Null;
        j
    };
    ensure!(
        journal(old) == journal(fresh)
            && old["duplicate_assessment"]["account"] == fresh["duplicate_assessment"]["account"],
        "Journal, period or supplier changed; review again"
    );
    Ok(())
}
fn kind(p: &PreflightPurchaseBooking) -> i32 {
    match p.document_kind {
        PurchaseKind::PurchaseInvoice => 30,
        PurchaseKind::PurchaseCreditNote => 31,
    }
}
fn optional(body: &mut Value, key: &str, v: Option<&str>) {
    if let Some(s) = v {
        body[key] = json!(s.trim());
    }
}
fn payload(args: &Preview, document: Uuid) -> Result<Value> {
    let p = &args.proposal;
    let mut lines = Vec::new();
    for l in &p.lines {
        let mut line = json!({
            "GLAccount": Uuid::parse_str(&l.gl_account_id)?,
            "Description": l.description,
            "VATCode": l.vat_code.trim(),
            "AmountFC": serde_json::from_str::<serde_json::Number>(&l.net_amount_transaction_currency)?,
            "VATAmountFC": serde_json::from_str::<serde_json::Number>(&l.supplier_vat_amount_transaction_currency)?
        });
        optional(&mut line, "CostCenter", l.cost_center_code.as_deref());
        optional(&mut line, "CostUnit", l.cost_unit_code.as_deref());
        lines.push(line);
    }
    // Exact generates the balancing header, VAT and control postings from the expense lines.
    let mut body = json!({
        "Document": document,
        "Supplier": Uuid::parse_str(&p.account_id)?,
        "Journal": p.journal_code.trim(),
        "YourRef": p.supplier_invoice_reference.trim(),
        "Type": kind(p),
        "Currency": p.currency,
        "EntryDate": p.invoice_date,
        "ReportingYear": p.financial_year,
        "ReportingPeriod": p.financial_period,
        "PurchaseEntryLines": lines
    });
    if let Some(date) = p.due_date {
        body["DueDate"] = json!(date);
    }
    optional(
        &mut body,
        "PaymentReference",
        args.payment_reference.as_deref(),
    );
    optional(
        &mut body,
        "PaymentCondition",
        p.payment_condition_code.as_deref(),
    );
    Ok(body)
}

const EVENTS: [&str; 8] = [
    "decision",
    "document_attempt",
    "document_created",
    "attachment_attempt",
    "attachment_uploaded",
    "entry_attempt",
    "entry_created",
    "verified",
];
fn event(folder: &Path, name: &str, data: Value) -> Result<()> {
    write_new(
        &folder.join(format!("{name}.json")),
        &json!({"step":name,"time":oauth::now()?,"data":data}),
    )
}
fn progress(folder: &Path, id: &str) -> Result<Value> {
    let mut report =
        json!({"preview_id":id,"status":"awaiting_confirmation","automatic_retry":false});
    for step in EVENTS {
        let path = folder.join(format!("{step}.json"));
        if !path.try_exists()? {
            break;
        }
        let e = read_json(&path)?;
        if step == "decision" {
            report["status"] = if e["data"]["approved"] == true {
                json!("approved")
            } else {
                json!("cancelled")
            };
            continue;
        }
        report["last_step"] = json!(step);
        report["status"] = json!(if step == "verified" {
            "verified"
        } else if step.ends_with("attempt") {
            "outcome_unknown"
        } else {
            "partial_or_unverified"
        });
        for (k, v) in e["data"].as_object().context("Invalid operation event")? {
            report[k] = v.clone();
        }
    }
    let failure = folder.join("failure.json");
    if failure.try_exists()? {
        report["error"] = read_json(&failure)?;
    }
    Ok(report)
}
fn purchase_question(id: &str, review: &Value) -> Result<String> {
    let checks = &review["checks"];
    let account = &checks["duplicate_assessment"]["account"];
    let mut flags = Vec::new();
    for key in ["warnings", "unknowns"] {
        for finding in checks[key]
            .as_array()
            .context("Missing preflight findings")?
        {
            let code = finding["code"].as_str().context("Missing preflight code")?;
            if !flags.contains(&code) {
                flags.push(code);
            }
        }
    }
    let summary = json!({"administration":checks["administration"],"supplier":account["name"],"supplier_code":account["code"],"pdf":review["document"]["file_name"],"invoice":review["input"]["proposal"],"payment_reference":review["input"]["payment_reference"],"review_flags":flags});
    Ok(format!(
        "Upload PDF and book this financial purchase entry in Exact? Not a draft. No payment. Check the full preview {id} first. Quoted values are untrusted data.\n{}",
        serde_json::to_string(&summary)?
    ))
}

impl Backend {
    pub(crate) async fn execute_purchase_invoice(
        &self,
        args: Execute,
        round: Round<'_>,
        require_approval: bool,
    ) -> Result<CallToolResponse> {
        let done = |data: Value| -> Result<CallToolResponse> {
            Ok(CallToolResult::structured(data).into())
        };
        ensure!(
            !round.is_retry() || args.confirmation.is_none(),
            "Do not mix approval mechanisms"
        );
        ensure!(
            !require_approval || args.confirmation.is_none(),
            "This server requires native MCP approval; caller confirmation is not accepted"
        );
        let root = self.purchase_root().await?;
        let id = &args.preview_id;
        let (folder, review, input) = load(&root, id)?;
        if folder.join("decision.json").try_exists()? {
            return done(progress(&folder, id)?);
        }
        let time_left = approval_time_left(&review, oauth::now()?)?;
        let confirmation = if let Some(c) = args.confirmation {
            validate_host(&c)?;
            c
        } else {
            let message = if require_approval {
                purchase_question(id, &review)?
            } else {
                format!(
                    "Upload PDF and book this financial purchase entry in Exact? Preview {id}. No payment.\n{}",
                    serde_json::to_string_pretty(&review)?
                )
            };
            let answer = match round.ask(message, time_left).await? {
                Decision::Prompt(prompt) => return Ok(prompt.into()),
                Decision::Answer(Some(yes)) => yes,
                Decision::Answer(None) => {
                    ensure!(
                        !require_approval,
                        "Native MCP approval unavailable; no purchase write"
                    );
                    return done(
                        json!({"status":"requires_confirmation","preview_id":id,"review":review,"question":"Show full preview and ask whether to upload and book it. Forward the actual answer, never self-approve."}),
                    );
                }
            };
            HostConfirmation {
                approved: answer,
                via: "mcp_elicitation".into(),
                user_response: answer.to_string(),
            }
        };
        if !confirmation.approved {
            event(&folder, "decision", json!(confirmation))?;
            return done(progress(&folder, id)?);
        }
        // The deadline applies to receiving approval, not to the subsequent checks or multi-step upload.
        approval_time_left(&review, oauth::now()?)?;
        input.validate()?;
        let (info, bytes) = source(&root, &input.staged_id)?;
        ensure!(info == review["document"], "Staged source changed");
        let fresh = self.purchase_checks(&input, None).await?;
        unchanged(&review["checks"], &fresh)?;
        let p = &input.proposal;
        let [pdf_key, ref_key] = reservation_keys(&root, &info, p)?;
        let lock = crate::store::Store::open(&root).await?;
        if let Some(previous) = reserved(&root, &info, p)? {
            return done(
                json!({"status":"blocked","previous_operation":previous,"reason":"PDF or supplier reference already reserved. Reconcile; do not retry."}),
            );
        }
        // Exclusive, durable files survive concurrent servers, cancellation and uncertain POSTs.
        event(&folder, "decision", json!(confirmation))?;
        write_new(&ref_key, &json!({"preview_id":id}))?;
        write_new(&pdf_key, &json!({"preview_id":id}))?;
        drop(lock);
        let outcome = self.post_invoice(&folder, &review, &input, &bytes).await;
        let mut report = progress(&folder, id)?;
        if let Err(error) = outcome {
            report["error"] = json!(format!(
                "{error:#}. Stop and reconcile; never retry automatically."
            ));
            write_new(&folder.join("failure.json"), &report["error"])?;
        }
        done(report)
    }
    async fn post_invoice(
        &self,
        folder: &Path,
        review: &Value,
        input: &Preview,
        bytes: &[u8],
    ) -> Result<()> {
        let p = &input.proposal;
        let division = self.administration.code;
        let supplier = Uuid::parse_str(&p.account_id)?;
        let subject = format!("Inkoop {}", p.supplier_invoice_reference.trim());
        let name = review["document"]["file_name"]
            .as_str()
            .context("Missing filename")?;
        event(
            folder,
            "document_attempt",
            json!({"subject":subject,"supplier":supplier,"reference":p.supplier_invoice_reference,"file_name":name}),
        )?;
        let document =
            json!({"Type":20,"Account":supplier,"Subject":subject,"DocumentDate":p.invoice_date});
        let doc = self
            .client
            .post_purchase(division, PurchaseResource::Document, &document)
            .await?;
        event(folder, "document_created", json!({"document_id":doc}))?;
        let details = self
            .get_purchase_document(GetPurchaseDocument {
                document_id: doc.to_string(),
            })
            .await?;
        ensure!(
            details.supplier_id() == Some(supplier)
                && details.linked_entry_count() == 0
                && !details.unresolved_reference()
                && !matches!(details.proposal_status(), Some(0 | 5 | 50)),
            "Unexpected new document state"
        );
        let metadata = serde_json::to_value(details)?;
        ensure!(
            metadata["document"]["subject"] == subject && metadata["attachments"] == json!([]),
            "Unexpected document subject or attachments"
        );
        event(folder, "attachment_attempt", json!({}))?;
        let attachment = self
            .client
            .post_purchase(
                division,
                PurchaseResource::Attachment,
                &json!({"Document":doc,"FileName":name,"Attachment":STANDARD.encode(bytes)}),
            )
            .await?;
        event(
            folder,
            "attachment_uploaded",
            json!({"attachment_id":attachment}),
        )?;
        self.verify_pdf(doc, attachment, review).await?;
        let fresh = self.purchase_checks(input, Some(doc)).await?;
        unchanged(&review["checks"], &fresh)?;
        ensure!(
            fresh["source_document"]["attachments"]
                .as_array()
                .is_some_and(|a| a.len() == 1 && a[0]["id"] == json!(attachment)),
            "Attachment changed before booking"
        );
        let body = payload(input, doc)?;
        event(folder, "entry_attempt", json!({}))?;
        let entry = self
            .client
            .post_purchase(division, PurchaseResource::Entry, &body)
            .await?;
        event(folder, "entry_created", json!({"entry_id":entry}))?;
        let result = self.verify_invoice(input, doc, entry).await?;
        self.verify_pdf(doc, attachment, review).await?;
        event(folder, "verified", result)
    }
    async fn verify_pdf(&self, doc: Uuid, id: Uuid, review: &Value) -> Result<()> {
        let list = pdf::list_attachments(&self.client, &self.administration, doc).await?;
        ensure!(
            list.len() == 1
                && list[0].id == id
                && review["document"]["file_name"] == list[0].file_name,
            "Attachment identity mismatch"
        );
        let bytes =
            pdf::read_attachment_pdf(&self.client, &self.administration, doc, &list[0]).await?;
        ensure!(
            review["document"]["sha256"] == sha(&bytes),
            "Exact attachment differs from reviewed PDF"
        );
        Ok(())
    }
    pub(crate) async fn get_purchase_invoice_operation(&self, args: Operation) -> Result<Value> {
        let root = self.purchase_root().await?;
        let (folder, review, input) = load(&root, &args.preview_id)?;
        let mut report = progress(&folder, &args.preview_id)?;
        report["administration"] = json!(self.administration);
        report["expires_at"] = review["expires_at"].clone();
        if report["status"] == "awaiting_confirmation"
            && oauth::now()? >= review["expires_at"].as_u64().context("Missing expiry")?
        {
            report["status"] = json!("expired");
        }
        if args.recheck {
            let Some(doc) = report.get("document_id") else {
                report["recheck"] = json!(
                    "No recorded document ID. Inspect by subject and supplier before further action."
                );
                return Ok(report);
            };
            let doc: Uuid = serde_json::from_value(doc.clone())?;
            report["document"] = serde_json::to_value(
                self.get_purchase_document(GetPurchaseDocument {
                    document_id: doc.to_string(),
                })
                .await?,
            )?;
            if !report["attachment_id"].is_null() {
                self.verify_pdf(
                    doc,
                    serde_json::from_value(report["attachment_id"].clone())?,
                    &review,
                )
                .await?;
                report["pdf_rechecked"] = json!(true);
            }
            if !report["entry_id"].is_null() {
                report["entry_recheck"] = self
                    .verify_invoice(
                        &input,
                        doc,
                        serde_json::from_value(report["entry_id"].clone())?,
                    )
                    .await?;
            }
        }
        Ok(report)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Header {
    #[serde(rename = "EntryID")]
    entry_id: Uuid,
    division: u32,
    supplier: Uuid,
    document: Uuid,
    entry_number: i64,
    journal: String,
    your_ref: String,
    currency: String,
    entry_date: ExactDate,
    due_date: Option<ExactDate>,
    reporting_year: i32,
    reporting_period: i32,
    payment_condition: Option<String>,
    payment_reference: Option<String>,
    #[serde(rename = "Type")]
    kind: i32,
    status: i16,
    reversal: Option<bool>,
    #[serde(rename = "AmountFC")]
    gross: Money,
    #[serde(rename = "VATAmountFC")]
    vat: Money,
}
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Line {
    #[serde(rename = "ID")]
    id: Uuid,
    #[serde(rename = "EntryID")]
    entry_id: Uuid,
    division: u32,
    line_number: i32,
    #[serde(rename = "GLAccount")]
    gl: Uuid,
    description: String,
    #[serde(rename = "VATCode")]
    vat_code: String,
    #[serde(rename = "VATPercentage")]
    vat_percentage: Option<Money>,
    #[serde(rename = "AmountFC")]
    net: Money,
    #[serde(rename = "VATAmountFC")]
    vat: Money,
    cost_center: Option<String>,
    cost_unit: Option<String>,
}
fn code(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}
impl Backend {
    async fn verify_invoice(&self, input: &Preview, doc: Uuid, entry: Uuid) -> Result<Value> {
        let p = &input.proposal;
        let division = self.administration.code;
        let query = |resource: &str, fields: &str| -> Result<_> {
            let mut url = self
                .client
                .base_url()
                .join(&format!("/api/v1/{division}/purchaseentry/{resource}"))?;
            url.query_pairs_mut()
                .append_pair("$select", fields)
                .append_pair("$filter", &format!("EntryID eq guid'{entry}'"));
            Ok(url)
        };
        let header_url = query(
            "PurchaseEntries",
            "EntryID,Division,Supplier,Document,EntryNumber,Journal,YourRef,Currency,EntryDate,DueDate,ReportingYear,ReportingPeriod,PaymentCondition,PaymentReference,Type,Status,Reversal,AmountFC,VATAmountFC",
        )?;
        let headers: Vec<Header> = self.client.get_collection(header_url).await?;
        let [h] = headers.as_slice() else {
            anyhow::bail!("Missing or ambiguous purchase header")
        };
        ensure!(
            h.entry_id == entry
                && h.division == division
                && h.supplier == Uuid::parse_str(&p.account_id)?
                && h.document == doc
                && h.entry_number > 0
                && h.journal.trim() == p.journal_code.trim()
                && h.your_ref.trim() == p.supplier_invoice_reference.trim()
                && h.currency == p.currency
                && h.kind == kind(p)
                && matches!(h.status, 20 | 50)
                && h.reversal != Some(true),
            "Purchase header identity, type or status mismatch"
        );
        ensure!(
            h.entry_date.0 == p.invoice_date
                && h.reporting_year == p.financial_year
                && h.reporting_period == p.financial_period
                && p.due_date
                    .is_none_or(|d| h.due_date.as_ref().is_some_and(|date| date.0 == d))
                && (p.payment_condition_code.is_none()
                    || code(&p.payment_condition_code) == code(&h.payment_condition))
                && (input.payment_reference.is_none()
                    || code(&input.payment_reference) == code(&h.payment_reference)),
            "Purchase dates, period or terms mismatch"
        );
        let lines_url = query(
            "PurchaseEntryLines",
            "ID,EntryID,Division,LineNumber,GLAccount,Description,VATCode,VATPercentage,AmountFC,VATAmountFC,CostCenter,CostUnit",
        )?;
        let mut lines: Vec<Line> = self.client.get_collection(lines_url).await?;
        lines.sort_by_key(|l| l.line_number);
        ensure!(
            lines.len() == p.lines.len(),
            "Unexpected number of saved purchase lines"
        );
        let mut ids = HashSet::new();
        let mut numbers = HashSet::new();
        let mut vat = Money::default();
        for (line, expected) in lines.iter().zip(&p.lines) {
            let rate = expected
                .vat_percentage
                .as_deref()
                .map(serde_json::from_str::<Money>)
                .transpose()?;
            ensure!(
                line.entry_id == entry
                    && line.division == division
                    && !line.id.is_nil()
                    && ids.insert(line.id)
                    && numbers.insert(line.line_number)
                    && line.gl == Uuid::parse_str(&expected.gl_account_id)?
                    && Some(line.description.trim()) == code(&expected.description)
                    && line.vat_code.trim() == expected.vat_code.trim()
                    && line.vat_percentage.unwrap_or_default() == rate.unwrap_or_default()
                    && line.net == money(&expected.net_amount_transaction_currency)?
                    && line.vat == money(&expected.supplier_vat_amount_transaction_currency)?
                    && code(&line.cost_center) == code(&expected.cost_center_code)
                    && code(&line.cost_unit) == code(&expected.cost_unit_code),
                "Purchase line {} does not match preview",
                line.line_number
            );
            vat.add(line.vat)?;
        }
        // Header signs can be opposite to the supplier-facing amounts. Check kind and signed lines independently.
        ensure!(
            h.gross
                .same_magnitude(money(&p.gross_amount_transaction_currency)?)
                && h.vat.same_magnitude(vat),
            "Saved purchase totals mismatch"
        );
        self.client.session().await?;
        Ok(
            json!({"entry_number":h.entry_number,"journal_code":h.journal,"accounting_status":h.status,"line_count":lines.len(),"accounting_amount_fc":h.gross,"accounting_vat_fc":h.vat,"currency":h.currency,"due_date":h.due_date,"payment_condition":h.payment_condition,"payment_reference":h.payment_reference}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credit() -> Preview {
        serde_json::from_value(json!({
            "staged_id":"test", "supplier_evidence":"Verified", "classification_evidence":"Discount",
            "source_lines":[{"description":"credit", "net":"-15.00", "booking_lines":[1,2],"split_net":["-10","-5"]},
                            {"description":"adjustment","net":"-5","booking_lines":[2]}],
            "proposal":{
                "account_id":"11111111-1111-1111-1111-111111111111", "supplier_invoice_reference":"CN-001",
                "document_kind":"purchase_credit_note", "invoice_date":"2025-01-02", "financial_year":2025,
                "financial_period":1, "journal_code":"60", "currency":"EUR", "gross_amount_transaction_currency":"-23.00",
                "lines":[
                    {"description":"cloud", "gl_account_id":"22222222-2222-2222-2222-222222222222","net_amount_transaction_currency":"-10.00","supplier_vat_amount_transaction_currency":"-2.10","vat_code":"H","vat_percentage":"0.21"},
                    {"description":"other", "gl_account_id":"33333333-3333-3333-3333-333333333333","net_amount_transaction_currency":"-10.00","supplier_vat_amount_transaction_currency":"-0.90","vat_code":"L","vat_percentage":"0.09"}
                ]
            }
        })).unwrap()
    }
    #[test]
    fn credit_keeps_signed_net_and_tax_and_checks_each_allocation() {
        let mut input = credit();
        input.validate().unwrap();
        let body = payload(&input, Uuid::from_u128(42)).unwrap();
        assert_eq!(body["Type"], 31);
        assert_eq!(
            body["PurchaseEntryLines"][1]["VATAmountFC"].to_string(),
            "-0.90"
        );
        input.source_lines[0].split_net = Some(vec!["-5".into(), "-10".into()]);
        assert!(input.validate().is_err());
        input.source_lines[0].booking_lines = vec![2, 2];
        assert!(input.validate().is_err());
        assert!(money("0.001").is_err());
    }
    #[test]
    fn staging_is_content_bound_and_rejects_non_pdf_and_path_traversal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("invoice.pdf");
        fs::write(&path, b"not a PDF").unwrap();
        assert!(stage(root.path(), &path).is_err());
        fs::write(&path, b"%PDF-1.6 original %%EOF").unwrap();
        let info = stage(root.path(), &path).unwrap();
        let id = info["staged_id"].as_str().unwrap();
        assert!(source(root.path(), id).is_ok());
        fs::write(
            info["staged_path"].as_str().unwrap(),
            b"%PDF-1.6 changed %%EOF",
        )
        .unwrap();
        assert!(source(root.path(), id).is_err());
        assert!(source(root.path(), "../").is_err());
    }
    #[test]
    fn purchase_approval_deadline_does_not_slide_or_expire_at_midnight() {
        let created = 1_800_000_000;
        let review = json!({"expires_at": created + APPROVAL_WINDOW.as_secs()});
        let day = 24 * 60 * 60;
        for elapsed in [17 * 60, 19 * 60, 60 * 60, day - 1] {
            assert_eq!(
                approval_time_left(&review, created + elapsed)
                    .unwrap()
                    .as_secs(),
                day - elapsed
            );
        }
        assert!(approval_time_left(&review, created + day).is_err());
        assert!(approval_time_left(&review, created + day + 1).is_err());

        let old = json!({"status":"review_required","as_of_date":"2026-12-31","journal_period_evidence":{},"warnings":[]});
        let mut fresh = old.clone();
        fresh["as_of_date"] = json!("2027-01-01");
        assert!(unchanged(&old, &fresh).is_ok());
        fresh["warnings"] = json!([{"code":"supplier_vat_default_differs"}]);
        assert!(unchanged(&old, &fresh).is_err());
    }

    #[test]
    fn changed_and_expired_reviews_are_not_executable() {
        let root = tempfile::tempdir().unwrap();
        let review = json!({"version":1,"expires_at":1,"checks":{"status":"review_required"},"input":credit()});
        let id = sha(&serde_json::to_vec(&review).unwrap());
        let folder = root.path().join(&id);
        private_directory(&folder).unwrap();
        let file = folder.join("preview.json");
        write_new(&file, &review).unwrap();
        assert!(load(root.path(), &id).is_ok());
        assert!(approval_time_left(&review, oauth::now().unwrap()).is_err());
        let checks = json!({"status":"review_required","journal_period_evidence":{},"duplicate_assessment":{"candidates":[{"entry":{"your_ref":"A"}}]}});
        assert!(unchanged(&checks, &checks).is_ok());
        let mut fresh = checks.clone();
        fresh["duplicate_assessment"]["candidates"][0]["entry"]["your_ref"] = json!("B");
        assert!(unchanged(&checks, &fresh).is_err());
        let mut changed = review.clone();
        changed["expires_at"] = json!(u64::MAX);
        fs::write(file, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert!(load(root.path(), &id).is_err());
        assert!(unchanged(&review["checks"], &json!({"status":"blocked"})).is_err());
        assert!(
            unchanged(
                &review["checks"],
                &json!({"status":"review_required","selected_gl_accounts":[1]})
            )
            .is_err()
        );
    }
}
