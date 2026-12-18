//! A context digest identifies a seed globally. It does not establish that this
//! connection was given the seed or that a cursor belongs to the same query.
use super::*;

type Key = [u8; 32];

#[derive(Default)]
pub(super) struct Evidence {
    cursors: HashSet<Key>,
    selections: HashMap<Key, Budget>,
}

fn key(value: &Value) -> Key {
    // JSON object key order is not significant across client implementations.
    let mut canonical = value.clone();
    canonical.sort_all_objects();
    Sha256::digest(canonical.to_string()).into()
}

fn page_key(method: Method, params: &Value, offset: &Value) -> Key {
    let mut query = params.clone();
    if let Some(fields) = query.as_object_mut() {
        fields.remove("workspace_id");
        fields.remove("thread_id");
        fields.remove("parser_fingerprint");
        fields.remove("index_revision");
        fields.remove("offset");
    }
    key(&json!([method, query, offset]))
}

impl Evidence {
    pub(super) fn authorize(&self, method: Method, params: &Value) -> sdk::Result<()> {
        let invalid = || failure("invalid_params", "Invalid evidence parameters");
        let object = params.as_object().ok_or_else(invalid)?;
        if matches!(method, Method::ContextPage | Method::ContextRead) {
            let field = if method == Method::ContextRead {
                "annotation_id"
            } else {
                "offset"
            };
            if object.keys().any(|name| {
                !matches!(name.as_str(), "thread_id" | "workspace_id" | "context") && name != field
            }) || !self.cursors.contains(&key(&params["context"]))
            {
                return Err(invalid());
            }
            return Ok(());
        }
        if !params["frontiers"].is_string() {
            return Err(invalid());
        }
        if method.is_memory()
            && (object.contains_key("threads")
                || object.get("scope").is_some_and(|scope| scope != "active"))
        {
            return Err(failure(
                "thread_mismatch",
                "Memory is restricted to the attached Thread",
            ));
        }
        if params["offset"].as_u64().is_some_and(|offset| offset > 0) {
            let revision = if method.is_memory() {
                "index_revision"
            } else {
                "parser_fingerprint"
            };
            if !params[revision].is_string()
                || !self
                    .cursors
                    .contains(&page_key(method, params, &params["offset"]))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }

    fn remember(&mut self, cursor: Key) {
        if self.cursors.len() >= 4096 {
            self.cursors.clear();
        }
        self.cursors.insert(cursor);
    }

    pub(super) fn record(&mut self, method: Method, params: &Value, result: &mut Value) {
        if method.is_memory() && result["done"] == false {
            self.remember(page_key(method, params, &result["next"]));
        }
        if method.is_treesitter() && result["next_offset"].is_number() {
            self.remember(page_key(method, params, &result["next_offset"]));
        }
        if result["context"].is_object() {
            self.remember(key(&result["context"]));
        }
        if method == Method::LspStatus || !result["root"].is_object() {
            return;
        }
        let root = &result["root"];
        let selection = key(&json!([
            result["frontiers"],
            root["document_id"],
            root["start"],
            root["end"]
        ]));
        for source in ["semantic", "lsp"] {
            if !result[source].is_object() {
                continue;
            }
            // A long-running connection must not accumulate unbounded history.
            if (self.selections.len() >= 4096 && !self.selections.contains_key(&selection))
                || !self
                    .selections
                    .entry(selection)
                    .or_default()
                    .admit(&result[source])
            {
                result[source] = Value::Null;
                result["coverage"][source] = "budget_exhausted".into();
                continue;
            }
            if let Some(regions) = result[source]["regions"].as_array() {
                for region in regions {
                    let context = &region["preview"]["context"];
                    if context.is_object() {
                        self.remember(key(context));
                    }
                }
            }
        }
    }
}

#[derive(Clone, Default)]
struct Budget {
    positions: usize,
    links: usize,
    targets: HashSet<String>,
    regions: usize,
    previews: usize,
}

impl Budget {
    // Reject a whole projection rather than leave dangling link or region indexes.
    fn admit(&mut self, report: &Value) -> bool {
        let mut next = self.clone();
        next.positions += report["positions"].as_array().map_or(0, Vec::len);
        next.links += report["links"].as_array().map_or(0, Vec::len);
        if let Some(regions) = report["regions"].as_array() {
            next.regions += regions.len();
            for region in regions {
                if let Some(id) = region["document_id"].as_str() {
                    next.targets.insert(id.to_owned());
                }
                if let Some(preview) = region.get("preview") {
                    next.previews += preview.to_string().len();
                }
            }
        }
        if next.positions > 24
            || next.links > 96
            || next.targets.len() > 8
            || next.regions > 48
            || next.previews > 128 * 1024
        {
            return false;
        }
        *self = next;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cumulative_limits_preserve_direct_discussions() {
        let mut evidence = Evidence::default();
        let mut page = json!({
            "frontiers":"v1","root":{"document_id":"one","start":1,"end":2},
            "threads":[{"body":"direct"}],
            "semantic":{"regions":[{"preview":{"text":"x".repeat(80*1024)}}]},
            "lsp":{"regions":[{"preview":{"text":"y".repeat(80*1024)}}]}
        });
        evidence.record(Method::ContextSelection, &Value::Null, &mut page);
        assert!(page["semantic"].is_object());
        assert!(page["lsp"].is_null());
        assert_eq!(page["coverage"]["lsp"], "budget_exhausted");
        assert_eq!(page["threads"][0]["body"], "direct");
        let mut report = json!({
            "frontiers":"v1","root":page["root"],
            "lsp":{"positions":vec![1;24]}
        });
        evidence.record(Method::LspReferences, &Value::Null, &mut report);
        assert!(report["lsp"].is_object());
        report["lsp"] = json!({"positions":[1]});
        evidence.record(Method::LspHover, &Value::Null, &mut report);
        assert!(report["lsp"].is_null());
        report["frontiers"] = json!("v2");
        report["lsp"] = json!({"positions":[1]});
        evidence.record(Method::LspHover, &Value::Null, &mut report);
        assert!(report["lsp"].is_object());
    }

    #[test]
    fn preview_handle_stays_on_its_issuing_connection() {
        let mut evidence = Evidence::default();
        let context = json!({"context_id":"a","seed":{"frontiers":"pinned"}});
        let mut result = json!({"frontiers":"pinned","root":{"document_id":"one","start":3,"end":5},
            "lsp":{"regions":[{"preview":{"context":context}}]}});
        let mut request = json!({"context":context,"offset":0});
        evidence.record(Method::LspDefinition, &Value::Null, &mut result);
        assert!(evidence.authorize(Method::ContextPage, &request).is_ok());
        assert!(
            Evidence::default()
                .authorize(Method::ContextPage, &request)
                .is_err()
        );
        request["context"]["seed"]["frontiers"] = json!("changed");
        assert!(evidence.authorize(Method::ContextPage, &request).is_err());
    }
}
