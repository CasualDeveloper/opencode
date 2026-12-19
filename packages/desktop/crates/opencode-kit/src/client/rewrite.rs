//! Rewriting a session's queued prompts, as Desktop's `session/composer/queue.ts` does. The
//! server's inbox can't reorder, so a reorder or a queued edit re-admits the changed suffix under
//! new ids and only then cancels the originals (`rewrite`, `queue.ts:318-419`); a steered edit
//! admits its replacement and then cancels the original (`sendEdit`, `queue.ts:275-314`). Each
//! step reports its progress, so the app's queue machine knows how far a failed or timed-out
//! change got.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{Map, Value, json};

use super::{Expect, Prompt, Server, encode_component, list, message_id};
use crate::model::{Attachment, media_hash};
use crate::wire_error::{WireError, WireKind};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Withdrawal {
    Withdrawn,
    Delivered,
}

/// How far a rewrite got (`MutationProgress` and the `mutation.*` events).
#[derive(Clone, Debug, PartialEq)]
pub enum Progress {
    /// Each inbox id the rewrite replaces, with the id admitted in its place (`mutation.moved`).
    Moved(Vec<(String, String)>),
    /// A step it can't take back is in flight (`stage = "committed"`).
    Committed,
    /// The edited prompt's replacement is admitted (`mutation.admitted`).
    Admitted,
    /// An inbox id the rewrite withdrew or cancelled (`progress.hidden`).
    Hidden(String),
}

/// An edit's replacement for `original`, in the rewrite of its queue position.
pub struct Replace {
    pub original: String,
    /// The admission body ([`edited_admission`]), without its id or delivery.
    pub admission: Value,
    /// The ids minted when the edit was confirmed, by the inbox id each replaces.
    pub moved: HashMap<String, String>,
}

impl Server {
    /// The session's inbox as the server lists it now, raw.
    pub async fn inbox_items(&self, session: &str) -> Result<Vec<Value>, WireError> {
        self.read_media_refs(&format!("/api/session/{session}/inbox")).await.map(|v| list(&v))
    }

    /// A DELETE also succeeds when delivery won. Only the exact message's typed
    /// not-found response proves that the composer may take the prompt back.
    pub async fn withdraw(&self, session: &str, id: &str) -> Result<Withdrawal, WireError> {
        if let Err(error) = self.cancel_inbox(session, id).await {
            if !error.transient() { return Err(error); }
            // Cancellation is idempotent, including a lost acknowledgement.
            self.cancel_inbox(session, id).await?;
        }
        self.delivery_receipt(session, id).await
    }

    async fn delivery_receipt(&self, session: &str, id: &str) -> Result<Withdrawal, WireError> {
        let path = format!("/api/session/{}/message/{}", encode_component(session), encode_component(id));
        match self.read_media_refs(&path).await {
            Ok(v) if v["data"]["id"] == id => Ok(Withdrawal::Delivered),
            Ok(_) => Err(WireError::new("GET", &path, WireKind::Shape("wrong message receipt".into()))),
            Err(error) if error.is_message_not_found() => Ok(Withdrawal::Withdrawn),
            Err(error) => Err(error),
        }
    }

    /// A cancellation or commit can release the last blob reference. Carry the
    /// bytes in the returned draft and in any payload the removal toast can re-admit.
    pub async fn pin_files(&self, files: &mut [Attachment], payload: Option<&mut Value>) -> Result<(), WireError> {
        let mut pinned = HashMap::new();
        for file in files {
            if let Some(hash) = file.media.take() {
                let bytes = self.media(&hash).await?;
                file.bytes = bytes.into();
                pinned.insert(hash, file.bytes.clone());
            }
        }
        if let Some(rows) = payload.and_then(|p| p.get_mut("files")).and_then(Value::as_array_mut) {
            for file in rows {
                let Some(hash) = file["uri"].as_str().and_then(media_hash) else { continue };
                let bytes = match pinned.get(hash) {
                    Some(bytes) => bytes.clone(),
                    None => self.media(hash).await?.into(),
                };
                let mime = file["mime"].as_str().unwrap_or("application/octet-stream");
                file["uri"] = super::data_url(mime, &bytes).into();
            }
        }
        Ok(())
    }

    /// Delivery can move the prompt between these reads; check the inbox first.
    async fn holds_prompt(&self, session: &str, id: &str) -> bool {
        let listed = self.inbox_items(session).await.is_ok_and(|items| items.iter().any(|i| i["id"] == id));
        listed || self.delivery_receipt(session, id).await == Ok(Withdrawal::Delivered)
    }

    /// Admits `body` under `id` (`data.session.prompt`).
    async fn admit(&self, session: &str, id: &str, body: &Value) -> Result<(), WireError> {
        let mut body = body.clone();
        body["id"] = id.into();
        self.write_bytes(&format!("/api/session/{session}/prompt"), body.to_string().into_bytes(), Expect::Prompt(Some(id))).await.map(|_| ())
    }

    /// Re-admits the session's queued prompts from the first that moves, in `order` (the server's
    /// own order when `None`), with `replace` substituted for its original, then cancels the
    /// originals. A copy that fails withdraws the copies already in, so the queue is left as it
    /// was; once every copy is in, the originals go whatever it takes.
    pub async fn rewrite_queue(
        &self,
        session: &str,
        order: Option<&[String]>,
        replace: Option<&Replace>,
        abort: &AtomicBool,
        progress: &mut (dyn FnMut(Progress) + Send),
    ) -> Result<(), WireError> {
        let aborted = || abort.load(Ordering::SeqCst);
        if aborted() {
            return Err("aborted".into());
        }
        let pending = self.inbox_items(session).await?;
        if aborted() {
            return Err("aborted".into());
        }
        if pending.iter().any(|i| i["delivery"] == "queue" && i["type"] != "user") {
            return Err("Queued control items block reordering".into());
        }
        let current: Vec<&Value> = pending.iter().filter(|i| i["type"] == "user" && i["delivery"] == "queue").collect();
        let ordered: Vec<&Value> = match order {
            Some(ids) => ids.iter().filter_map(|id| current.iter().find(|i| i["id"] == id.as_str()).copied()).collect(),
            None => current.clone(),
        };
        let original = replace.map(|r| r.original.as_str());
        // An edited prompt delivered meanwhile is no longer queued; fail so the edit draft stays.
        if ordered.len() != current.len()
            || order.is_some_and(|ids| ids.len() != current.len() || ids.iter().collect::<std::collections::HashSet<_>>().len() != ids.len())
            || original.is_some_and(|o| !current.iter().any(|i| i["id"] == o))
        {
            return Err("Queued prompts changed before reordering".into());
        }
        let Some(changed) = ordered.iter().enumerate().position(|(k, i)| i["id"] != current[k]["id"] || original.is_some_and(|o| i["id"] == o)) else {
            return Ok(());
        };
        self.rewrite_suffix(session, &current, &ordered, changed, replace, abort, progress).await
    }

    /// Puts a removed prompt back (the "Removed from queue" toast's Undo): `body` admitted under
    /// `id`, then, if it was queued, moved back to index `at` among the queued prompts by
    /// re-admitting the suffix behind it, as a reorder does. Once it's in, a failed move leaves
    /// it last rather than out.
    pub async fn restore_queued(&self, session: &str, id: &str, body: &Value, at: usize) -> Result<(), WireError> {
        self.restore_queued_with_progress(session, id, body, at, &mut |_| {}).await
    }

    /// Like [`Self::restore_queued`], reporting the suffix rewrite even if it only partly succeeds.
    pub async fn restore_queued_with_progress(
        &self,
        session: &str,
        id: &str,
        body: &Value,
        at: usize,
        progress: &mut (dyn FnMut(Progress) + Send),
    ) -> Result<(), WireError> {
        if let Err(e) = self.admit(session, id, body).await
            && !self.holds_prompt(session, id).await
        {
            return Err(e);
        }
        if body["delivery"] != "queue" {
            return Ok(());
        }
        let pending = self.inbox_items(session).await?;
        let queued: Vec<String> =
            pending.iter().filter(|i| i["type"] == "user" && i["delivery"] == "queue").filter_map(|i| i["id"].as_str().map(str::to_owned)).collect();
        // Delivered already, or already where it was.
        let Some(now) = queued.iter().position(|q| q == id) else { return Ok(()) };
        if at >= now {
            return Ok(());
        }
        let mut order = queued;
        let restored = order.remove(now);
        order.insert(at, restored);
        // In and kept even if the move fails: last in the queue beats lost.
        self.rewrite_queue(session, Some(&order), None, &AtomicBool::new(false), progress).await.or(Ok(()))
    }

    /// Moves queued prompt `id` ahead of the session's queued prompts — or immediately after the
    /// last still-queued item in `after` when an offline drain queued multiple queue-first prompts
    /// in order — by re-admitting the changed suffix against the server's live inbox.
    pub async fn rewrite_queue_first(
        &self,
        session: &str,
        id: &str,
        after: &[String],
        abort: &AtomicBool,
        progress: &mut (dyn FnMut(Progress) + Send),
    ) -> Result<(), WireError> {
        if abort.load(Ordering::SeqCst) {
            return Err("aborted".into());
        }
        let pending = self.inbox_items(session).await?;
        if abort.load(Ordering::SeqCst) {
            return Err("aborted".into());
        }
        if pending.iter().any(|i| i["delivery"] == "queue" && i["type"] != "user") {
            return Err("Queued control items block reordering".into());
        }
        let current: Vec<&Value> = pending.iter().filter(|i| i["type"] == "user" && i["delivery"] == "queue").collect();
        let Some(pos) = current.iter().position(|i| i["id"] == id) else {
            // Already delivered or cancelled on the server: nothing left to reorder.
            return Ok(());
        };
        let insert_at = current
            .iter()
            .enumerate()
            .rev()
            .find(|&(k, i)| k != pos && after.iter().any(|a| i["id"] == a.as_str()))
            .map_or(0, |(k, _)| if k < pos { k + 1 } else { k });
        if insert_at == pos {
            return Ok(());
        }
        let mut ordered = current.clone();
        let target = ordered.remove(pos);
        ordered.insert(insert_at, target);
        let Some(changed) = ordered.iter().enumerate().position(|(k, i)| i["id"] != current[k]["id"]) else {
            return Ok(());
        };
        self.rewrite_suffix(session, &current, &ordered, changed, None, abort, progress).await
    }

    async fn withdraw_replacements(
        &self,
        session: &str,
        replacements: &[String],
        progress: &mut (dyn FnMut(Progress) + Send),
    ) {
        for id in replacements {
            if self.withdraw(session, id).await == Ok(Withdrawal::Withdrawn) {
                progress(Progress::Hidden(id.clone()));
            }
        }
    }

    async fn rewrite_suffix(
        &self,
        session: &str,
        current: &[&Value],
        ordered: &[&Value],
        changed: usize,
        replace: Option<&Replace>,
        abort: &AtomicBool,
        progress: &mut (dyn FnMut(Progress) + Send),
    ) -> Result<(), WireError> {
        let aborted = || abort.load(Ordering::SeqCst);
        let moved: Vec<(String, String)> = ordered[changed..]
            .iter()
            .map(|i| {
                let id = id_of(i);
                let next = replace.and_then(|r| r.moved.get(&id).cloned()).unwrap_or_else(message_id);
                (id, next)
            })
            .collect();
        progress(Progress::Moved(moved.clone()));
        let mut replacements: Vec<String> = Vec::new();
        for (item, (old, id)) in ordered[changed..].iter().zip(&moved) {
            let admission = match replace.filter(|r| r.original == *old) {
                Some(r) => with_delivery(&r.admission, "queue"),
                None => copy(&item["payload"]),
            };
            // A rewrite stopped by its bound withdraws what it sent, as a failed one does.
            if aborted() {
                self.withdraw_replacements(session, &replacements, progress).await;
                return Err("aborted".into());
            }
            // Recorded before sending: the server can admit a prompt whose response then fails.
            replacements.push(id.clone());
            if let Err(e) = self.admit(session, id, &admission).await {
                self.withdraw_replacements(session, &replacements, progress).await;
                return Err(e);
            }
        }
        if aborted() {
            self.withdraw_replacements(session, &replacements, progress).await;
            return Err("aborted".into());
        }
        // Every copy is in, so the originals must go, however long that takes, or the queue
        // holds both.
        progress(Progress::Committed);
        // An edit cancels last first: the strip shows each original until it goes, so its copies
        // never show out of order.
        let copies: HashMap<_, _> = moved.iter().map(|(old, new)| (old.as_str(), new.as_str())).collect();
        let mut result = Ok(());
        let suffix = &current[changed..];
        for index in 0..suffix.len() {
            let item = suffix[if replace.is_some() { suffix.len() - 1 - index } else { index }];
            let original = id_of(item);
            let edited = replace.is_some_and(|r| r.original == original);
            // Finish every pair even if a previous cancellation failed.
            let settled = self.retire_original(session, &original, copies[original.as_str()], edited, progress).await;
            result = result.and(settled);
        }
        result
    }

    /// A steered edit: `admission` steers under `id` in place of `original`, which then goes. An
    /// original the server delivered meanwhile keeps the edit draft instead of sending twice.
    pub async fn steer_edit(&self, session: &str, original: &str, id: &str, admission: &Value, abort: &AtomicBool, progress: &mut (dyn FnMut(Progress) + Send)) -> Result<(), WireError> {
        if abort.load(Ordering::SeqCst) {
            return Err("aborted".into());
        }
        let pending = self.inbox_items(session).await?;
        if !pending.iter().any(|i| i["id"] == original && i["type"] == "user" && i["delivery"] == "queue") {
            return Err("Queued prompt was delivered before the edit".into());
        }
        if abort.load(Ordering::SeqCst) {
            return Err("aborted".into());
        }
        // A steered replacement can be delivered before a withdrawal reaches it, so the bound
        // waits for the admission and the edit returns only if it really did not go out.
        progress(Progress::Committed);
        // An answer can be lost after the server admitted the steer: its receipt decides, so the
        // edit never both goes out and comes back to the composer.
        if let Err(e) = self.admit(session, id, &with_delivery(admission, "steer")).await
            && !self.holds_prompt(session, id).await
        {
            return Err(e);
        }
        self.retire_original(session, original, id, true, progress).await
    }

    /// Delivery can win after the initial listing. Compensate only this pair,
    /// and never return an edit as unsent if its replacement may have run.
    async fn retire_original(&self, session: &str, original: &str, id: &str, edited: bool, progress: &mut (dyn FnMut(Progress) + Send)) -> Result<(), WireError> {
        match self.withdraw(session, original).await {
            Ok(Withdrawal::Withdrawn) => {
                if edited { progress(Progress::Admitted); }
                progress(Progress::Hidden(original.to_owned()));
                Ok(())
            }
            Ok(Withdrawal::Delivered) => {
                if self.withdraw(session, id).await == Ok(Withdrawal::Withdrawn) {
                    progress(Progress::Hidden(id.to_owned()));
                } else if edited {
                    progress(Progress::Admitted);
                }
                Err("Queued prompt was delivered during the change".into())
            }
            Err(error) => {
                if edited { progress(Progress::Admitted); }
                Err(error)
            }
        }
    }
}

fn id_of(item: &Value) -> String {
    item["id"].as_str().unwrap_or_default().to_owned()
}

/// Applies `delivery` (`"queue"` or `"steer"`) to an admission body
/// (`packages/app/src/session/composer/queue.ts:288-295, 308`): only `"queue"` sets `resume: false`;
/// `"steer"` omits `resume`.
fn with_delivery(admission: &Value, delivery: &str) -> Value {
    let mut body = admission.clone();
    body["delivery"] = delivery.into();
    if delivery == "queue" {
        body["resume"] = false.into();
    } else if let Some(obj) = body.as_object_mut() {
        obj.remove("resume");
    }
    body
}

/// The admission that puts back a queued prompt the server held as `payload`, as it was, with
/// `delivery`.
pub fn readmission(_session: &str, payload: &Value, delivery: &str) -> Value {
    with_delivery(&copy(payload), delivery)
}

/// A queued prompt re-admitted as it is (`packages/app/src/session/composer/queue.ts:375-393`).
/// `sessionID` is passed in the URL path only (`packages/protocol/src/groups/session.ts`).
fn copy(payload: &Value) -> Value {
    let mut body = json!({ "text": payload["text"], "delivery": "queue", "resume": false });
    if let Some(files) = payload["files"].as_array() {
        body["files"] = files.iter().map(|f| file_input(f, f.get("mention").cloned())).collect();
    }
    for key in ["agents", "skills", "metadata"] {
        if !payload[key].is_null() {
            body[key] = payload[key].clone();
        }
    }
    body
}

fn file_input(file: &Value, mention: Option<Value>) -> Value {
    let mut v = json!({ "uri": stored_uri(file) });
    if !file["source"].is_null() {
        v["source"] = file["source"].clone();
    }
    // Prod uses `Schema.optionalKey` for `name`, rejecting explicit `null` with HTTP 400.
    if !file["name"].is_null() {
        v["name"] = file["name"].clone();
    }
    if !file["description"].is_null() {
        v["description"] = file["description"].clone();
    }
    if let Some(m) = mention.filter(|m| !m.is_null()) {
        v["mention"] = m;
    }
    v
}

/// Re-admit the captured bytes, not whatever occupies the original path now.
/// `file_input` preserves that path as source metadata.
fn stored_uri(file: &Value) -> String {
    if let Some(uri) = file["uri"].as_str() {
        return uri.to_owned();
    }
    if file["data"].is_null() && let Some(uri) = file["source"]["uri"].as_str() {
        return uri.to_owned();
    }
    format!("data:{};base64,{}", file["mime"].as_str().unwrap_or_default(), file["data"].as_str().unwrap_or_default())
}

/// Whether a stored file is one the composer added itself (`isComposerAttachment`): those come
/// back to the composer when the prompt is edited; mentions and context files stay in the payload.
pub fn is_composer_file(file: &Value) -> bool {
    let source = &file["source"];
    let inline = source.is_null()
        || source["type"] == "inline"
        || source["uri"].as_str().is_some_and(|u| u.starts_with("data:") || u.starts_with("blob:"));
    if !inline {
        return false;
    }
    if file.get("mention").is_none_or(Value::is_null) {
        return true;
    }
    file["mime"].as_str().is_some_and(crate::model::Attachment::is_inline_media)
}

/// The text the queue shows and an edit loads (`queuedPromptText`).
pub fn queued_text(payload: &Value) -> String {
    match payload["metadata"]["displayText"].as_str().filter(|t| !t.is_empty()) {
        Some(t) => t.to_owned(),
        None => payload["text"].as_str().unwrap_or_default().to_owned(),
    }
}

fn listed<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v[key].as_array().map_or(&[], Vec::as_slice)
}

/// The admission that replaces a queued prompt with what the composer holds (`editedPromptInput`,
/// `queue.ts:524-608`). Removed attachments drop and added ones join; stored mentions and context
/// files the composer can't show stay while their mention text does, and the comment notes
/// appended to the original's model-visible text survive.
pub fn edited_admission(_session: &str, payload: &Value, prompt: &Prompt) -> Value {
    let request = prompt.body();
    let text = prompt.display_text.clone().unwrap_or_else(|| prompt.text.clone());
    let display = queued_text(payload);
    let original = payload["text"].as_str().unwrap_or_default();
    let notes = if !display.is_empty() && original.starts_with(&display) { &original[display.len()..] } else { "" };
    let mention = |m: &Value| -> Option<Value> {
        let t = m["text"].as_str()?;
        let at = text.find(t)?;
        let start = text[..at].encode_utf16().count();
        Some(json!({ "text": t, "start": start, "end": start + t.encode_utf16().count() }))
    };
    let mentioned = |v: &Value| v["mention"]["text"].as_str().is_none_or(|t| text.contains(t));
    let merge = |key: &str, same: &dyn Fn(&Value, &Value) -> bool, out: &dyn Fn(&Value) -> Value| -> Vec<Value> {
        let typed = listed(&request, key);
        listed(payload, key)
            .iter()
            .filter(|o| mentioned(o) && !typed.iter().any(|t| same(o, t)))
            .chain(typed.iter())
            .map(out)
            .collect()
    };
    // Prod uses `Schema.optionalKey` for `mention`, rejecting explicit `null` with HTTP 400.
    let agents = merge("agents", &|a, b| a["name"] == b["name"], &|a| {
        let mut v = json!({ "name": a["name"] });
        if let Some(m) = mention(&a["mention"]) {
            v["mention"] = m;
        }
        v
    });
    let skills = merge("skills", &|a, b| a["id"] == b["id"], &|s| {
        let mut v = json!({ "id": s["id"] });
        if let Some(m) = mention(&s["mention"]) {
            v["mention"] = m;
        }
        v
    });
    let typed = listed(&request, "files");
    let files: Vec<Value> = listed(payload, "files")
        .iter()
        .filter(|f| !is_composer_file(f) && mentioned(f) && !typed.iter().any(|t| t["uri"] == stored_uri(f).as_str()))
        .map(|f| file_input(f, mention(&f["mention"])))
        .chain(typed.iter().map(|f| {
            let mut v = json!({ "uri": f["uri"] });
            if !f["name"].is_null() {
                v["name"] = f["name"].clone();
            }
            if !f["mention"].is_null() {
                v["mention"] = f["mention"].clone();
            }
            v
        }))
        .collect();
    let mut metadata = payload["metadata"].as_object().cloned().unwrap_or_else(Map::new);
    // Presentation metadata reads only with a comments list; when the editor showed the notes as
    // text, the edit owns them and the comments go.
    metadata.insert("comments".into(), if notes.is_empty() { json!([]) } else { payload["metadata"]["comments"].clone() });
    metadata.insert("displayText".into(), text.clone().into());
    metadata.insert("attachments".into(), prompt.attachments.iter().map(crate::prompt::PathAttachment::json).collect());
    // `sessionID` is passed in the URL path only (`packages/protocol/src/groups/session.ts`).
    json!({
        "text": format!("{}{notes}", request["text"].as_str().unwrap_or_default()),
        "files": files,
        "agents": agents,
        "skills": skills,
        "metadata": metadata,
    })
}
