use super::*;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindSuppliers {
    name: Option<String>,
    vat_number: Option<String>,
    chamber_of_commerce: Option<String>,
    country: Option<String>,
    address: Option<String>,
    #[serde(default)]
    offset: usize,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all(deserialize = "PascalCase"))]
struct Supplier {
    #[serde(rename(deserialize = "ID"))]
    id: Uuid,
    division: u32,
    code: String,
    name: Option<String>,
    #[serde(rename(deserialize = "VATNumber"))]
    vat_number: Option<String>,
    chamber_of_commerce: Option<String>,
    country: Option<String>,
    address_line1: Option<String>,
    is_supplier: Option<bool>,
    blocked: Option<bool>,
}
fn normalized(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}
fn rank(s: &Supplier, q: &FindSuppliers) -> Option<(usize, Value)> {
    let mut matched = Vec::new();
    let mut conflicts = Vec::new();
    let mut weight = 0;
    for (field, input, actual, points) in [
        ("vat_number", &q.vat_number, &s.vat_number, 16),
        (
            "chamber_of_commerce",
            &q.chamber_of_commerce,
            &s.chamber_of_commerce,
            8,
        ),
        ("name", &q.name, &s.name, 4),
        ("country", &q.country, &s.country, 1),
        ("address", &q.address, &s.address_line1, 1),
    ] {
        if let (Some(a), Some(b)) = (input, actual) {
            let (a, b) = (normalized(a), normalized(b));
            if a.is_empty() || b.is_empty() {
                continue;
            }
            if a == b {
                matched.push(field);
                weight += points;
            } else if field == "name" && b.contains(&a) {
                matched.push("name_fragment");
                weight += 3;
            } else {
                conflicts.push(field);
            }
        }
    }
    (weight >= 3).then(|| {
        (
            weight,
            json!({"account":s,"matches":matched,"differences":conflicts}),
        )
    })
}
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct History {
    account_id: String,
    /// Number of recent entries to examine, 1–12, default 5.
    limit: Option<u32>,
}
impl Backend {
    pub(crate) async fn find_purchase_suppliers(&self, args: FindSuppliers) -> Result<Value> {
        ensure!(
            [&args.name, &args.vat_number, &args.chamber_of_commerce]
                .into_iter()
                .flatten()
                .any(|s| !normalized(s).is_empty()),
            "Provide a name, VAT number or KvK number"
        );
        let mut url = self.client.base_url().join(&format!(
            "/api/v1/{}/crm/Accounts",
            self.administration.code
        ))?;
        let fields = "ID,Division,Code,Name,VATNumber,ChamberOfCommerce,Country,AddressLine1,IsSupplier,Blocked";
        url.query_pairs_mut()
            .append_pair("$select", fields)
            .append_pair("$filter", "IsSupplier eq true");
        let rows: Vec<Supplier> = self.client.get_collection(url).await?;
        let mut seen = HashSet::new();
        let mut results = Vec::new();
        for s in rows {
            ensure!(
                s.division == self.administration.code
                    && !s.id.is_nil()
                    && seen.insert(s.id)
                    && s.is_supplier == Some(true),
                "Unexpected supplier scope or identity"
            );
            if let Some((score, row)) = rank(&s, &args) {
                results.push((std::cmp::Reverse(score), s.id, row));
            }
        }
        results.sort_by_key(|r| (r.0, r.1));
        let count = results.len();
        let page: Vec<_> = results
            .into_iter()
            .skip(args.offset)
            .take(20)
            .map(|r| r.2)
            .collect();
        Ok(
            json!({"administration":self.administration,"candidate_count":count,"candidates":page,"next_offset":(args.offset.saturating_add(20)<count).then(||args.offset+20),"interpretation":"Ranked identifier/name evidence, not an identity decision. Differences and multiple matches require user resolution. Never create or update a supplier from invoice text."}),
        )
    }
    pub(crate) async fn get_purchase_booking_history(&self, args: History) -> Result<Value> {
        let limit = args.limit.unwrap_or(5);
        ensure!((1..=12).contains(&limit), "Select 1–12 entries");
        let search = self
            .search_invoices(SearchInvoices {
                account_id: args.account_id.clone(),
                side: Side::Payable,
                query: None,
                entry_date_from: None,
                entry_date_to: None,
                limit: Some(limit),
                offset: 0,
            })
            .await?;
        let mut counts = BTreeMap::new();
        let mut sample = Vec::new();
        for entry in search.invoices {
            let details = serde_json::to_value(
                self.get_invoice_details(GetInvoiceDetails {
                    account_id: args.account_id.clone(),
                    side: Side::Payable,
                    entry_id: Some(entry.entry_id.to_string()),
                    entry_number: entry.entry_number,
                    journal_code: entry.journal_code,
                })
                .await?,
            )?;
            let header = &details["entry"];
            if header["status_code"] == 5 || header["reversal"] == true {
                continue;
            }
            let mut used = HashSet::new();
            for line in details["lines"]
                .as_array()
                .context("Missing history lines")?
            {
                if let (Some(gl), Some(vat)) =
                    (line["gl_account_id"].as_str(), line["vat_code"].as_str())
                {
                    used.insert((gl.to_owned(), vat.trim().to_owned()));
                }
            }
            for key in used {
                *counts.entry(key).or_insert(0usize) += 1;
            }
            sample.push(json!({"entry":header,"lines":details["lines"]}));
        }
        let frequencies: Vec<_> = counts
            .into_iter()
            .map(|((gl, vat), n)| json!({"gl_account_id":gl,"vat_code":vat,"entries":n}))
            .collect();
        Ok(
            json!({"administration":self.administration,"sample":sample,"frequencies":frequencies,"interpretation":"Recent accounting lines, excluding explicit reversals/rejections. Counts are per entry, not recommendations. Check current G/L, VAT, supplier defaults and original PDF separately."}),
        )
    }
}
