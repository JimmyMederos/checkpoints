use checkpoint_format::{JsonValue, RecordId};

use crate::error::Error;
use crate::js::{first_parent_js, js_map_key, js_truthy};
use crate::records::{EntryState, RecordStoreReader};

use super::{Divergence, DIVERGENCE_LIMIT};

/// `divergence(records, aId, bId, { limit = 1000 })` — see the struct docs.
pub(super) fn divergence(
    records: &RecordStoreReader,
    a_id: &str,
    b_id: &str,
    limit: Option<usize>,
) -> Result<Divergence, Error> {
    let limit = limit.unwrap_or(DIVERGENCE_LIMIT);
    if a_id == b_id {
        return Ok(Divergence {
            base: Some(JsonValue::from(a_id)),
            ahead: 0,
            behind: 0,
            complete: true,
        });
    }

    // Walk one ancestry up to the limit; a prune or the limit caps the
    // claim the result may make.
    let walk = |start: &str| -> Result<(Vec<JsonValue>, bool), Error> {
        let mut chain = Vec::new();
        let mut complete = true;
        let mut cursor = Some(JsonValue::from(start));
        while let Some(ref current) = cursor {
            if !js_truthy(current) || chain.len() >= limit {
                break;
            }
            let id = RecordId::new(crate::js::checked_record_id(current)?)?;
            let entry = records.read_if_present(&id)?;
            chain.push(JsonValue::from(entry.id.as_str()));
            if entry.state == EntryState::Pruned {
                complete = false;
                break;
            }
            cursor = first_parent_js(entry.record.as_ref().expect("present entry").value());
        }
        // Stopping at the limit is NOT reaching the root: counts are
        // provisional and the caller must be told.
        if cursor.as_ref().is_some_and(js_truthy) {
            complete = false;
        }
        Ok((chain, complete))
    };

    let (a_chain, a_complete) = walk(a_id)?;
    let (b_chain, b_complete) = walk(b_id)?;
    // bIndex: first occurrence index per id (JS Map.set keeps the FIRST
    // insertion's position; duplicate ids in a chain keep their earliest
    // index — `bIndex.set` would overwrite. JS overwrites on duplicates:
    // `new Map(b.chain.map((id, index) => [id, index]))` keeps the LAST
    // value for a repeated key. Reproduce exactly.)
    let mut b_index: Vec<(String, usize)> = Vec::new(); // js_map_key → index
    for (index, id) in b_chain.iter().enumerate() {
        let key = js_map_key(id)?;
        match b_index.iter_mut().find(|(k, _)| *k == key) {
            Some(slot) => slot.1 = index, // last wins, like the JS Map
            None => b_index.push((key, index)),
        }
    }
    for (index, id) in a_chain.iter().enumerate() {
        let key = js_map_key(id)?;
        if let Some((_, hit)) = b_index.iter().find(|(k, _)| *k == key) {
            return Ok(Divergence {
                base: Some(id.clone()),
                ahead: index,
                behind: *hit,
                complete: a_complete && b_complete,
            });
        }
    }
    Ok(Divergence {
        base: None,
        ahead: a_chain.len(),
        behind: b_chain.len(),
        complete: a_complete && b_complete,
    })
}
