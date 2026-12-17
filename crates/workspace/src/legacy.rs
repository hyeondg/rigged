//! Read compatibility for operation keys written as UUID@number. Rewriting
//! Loro would change the original frontiers, fork markers and Delta proofs.

use super::{Uuid, Value, parse_uuid, stable_uuid, validate_record_ids};
use anyhow::{Result, ensure};

// Most shared edits already use deterministic UUIDv8 keys. Tag the aliases
// so normal operations avoid a linear scan of the retained Loro history.
const PREFIX: &[u8; 2] = b"TM";

fn operation_keys(namespace: &str) -> bool {
    matches!(
        namespace,
        "operations" | "replies" | "statuses" | "bindings" | "renames"
    )
}

pub(super) fn key(namespace: &str, raw: &str) -> Result<Uuid> {
    if operation_keys(namespace)
        && let Some((base, number)) = raw.split_once('@')
    {
        parse_uuid(base, namespace)?;
        ensure!(
            !number.starts_with('0')
                && number.bytes().all(|c| c.is_ascii_digit())
                && number.parse::<u64>().is_ok(),
            "invalid_params: malformed legacy operation key"
        );
        // A single base could have multiple independent receipts.
        let mut bytes = stable_uuid("teammates:legacy-operation", raw).into_bytes();
        bytes[..PREFIX.len()].copy_from_slice(PREFIX);
        return Ok(Uuid::from_bytes(bytes));
    }
    parse_uuid(raw, namespace)
}

pub(super) fn reference(value: &mut Value) -> Result<()> {
    if let Some(raw) = value.as_str().filter(|s| s.contains('@')) {
        *value = key("operations", raw)?.to_string().into();
    }
    Ok(())
}

pub(super) fn project(namespace: &str, value: &mut Value) -> Result<()> {
    if !operation_keys(namespace) && namespace != "retired" {
        return Ok(());
    }
    for field in ["reply_id", "claim_id", "op_id"] {
        if let Some(id) = value.get_mut(field) {
            reference(id)?;
        }
    }
    for field in ["observed_reply_ids", "supersedes"] {
        if let Some(ids) = value.get_mut(field).and_then(Value::as_array_mut) {
            for id in ids {
                reference(id)?;
            }
        }
    }
    Ok(())
}

pub(super) fn original(map: &loro::LoroMap, namespace: &str, id: &str) -> Result<Option<String>> {
    if operation_keys(namespace)
        && Uuid::try_parse(id).is_ok_and(|uuid| {
            uuid.get_version() == Some(uuid::Version::Custom) && uuid.as_bytes().starts_with(PREFIX)
        })
    {
        for raw in map.keys().filter(|raw| raw.contains('@')) {
            if key(namespace, &raw)?.to_string() == id {
                return Ok(Some(raw.to_string()));
            }
        }
    }
    Ok(None)
}

pub(super) fn validate(namespace: &str, raw: &str, value: &Value) -> Result<()> {
    match validate_record_ids(namespace, raw, value) {
        Err(_) if operation_keys(namespace) || namespace == "retired" => {
            let mut projected = value.clone();
            project(namespace, &mut projected)?;
            validate_record_ids(namespace, &key(namespace, raw)?.to_string(), &projected)
        }
        result => result,
    }
}

pub(super) fn receipt(encoded: &str) -> Result<Value> {
    let mut result: Value = serde_json::from_str(encoded)?;
    if !encoded.contains('@') {
        return Ok(result);
    }
    for field in ["claims", "status_claims", "replies"] {
        if let Some(records) = result.get_mut(field).and_then(Value::as_array_mut) {
            for record in records {
                project("operations", record)?;
            }
        }
    }
    for pointer in ["/resolution/claim_ids", "/reopened_by_reply_ids"] {
        if let Some(ids) = result.pointer_mut(pointer).and_then(Value::as_array_mut) {
            for id in ids {
                reference(id)?;
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ReplyId, map_root, read_map, read_raw_map, read_record, validate_ids};
    use anyhow::Context;
    use loro::LoroDoc;
    use serde_json::json;

    #[test]
    fn old_operations_remain_distinct_without_mutating_the_checkout() -> Result<()> {
        let doc = LoroDoc::new();
        let base = Uuid::new_v4();
        let first = format!("{base}@1");
        let second = format!("{base}@2");
        for raw in [&first, &second] {
            doc.get_map(map_root("replies"))
                .insert(raw, json!({"reply_id":raw}).to_string())?;
            doc.get_map(map_root("operations"))
                .insert(raw, json!({"original":raw}).to_string())?;
            assert!(validate_ids(&json!({"op_id":raw})).is_err());
        }
        doc.commit();
        let before = doc.state_frontiers();
        let replies = read_map::<ReplyId>(&doc, "replies")?;
        assert_eq!(replies.len(), 2);
        for (id, reply) in &replies {
            assert_eq!(reply["reply_id"], id.to_string());
            let operation =
                read_record(&doc, "operations", &id.to_string())?.context("operation")?;
            let raw = operation["original"].as_str().context("key")?;
            assert_eq!(key("operations", raw)?, id.uuid());
        }
        let mut status = json!({"claim_id":second,"observed_reply_ids":[first]});
        project("statuses", &mut status)?;
        assert_eq!(
            status["observed_reply_ids"][0],
            key("replies", &first)?.to_string()
        );
        assert_eq!(doc.state_frontiers(), before);
        let alias = key("operations", &first)?.to_string();
        doc.get_map(map_root("operations")).insert(&alias, "{}")?;
        assert!(read_raw_map(&doc, "operations").is_err());
        Ok(())
    }
}
