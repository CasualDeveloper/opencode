use opencode_kit::client::Server;
use opencode_kit::prompt::inline_attachment_key;
use opencode_kit::wire_error::WireError;

use super::SavedDraft;

impl SavedDraft {
    /// The same words, pills, files, paths, context and quotes, wherever the caret is.
    pub fn same_words(&self, other: &SavedDraft) -> bool {
        self.entry == other.entry
            && self.files == other.files
            && self.dehydrated == other.dehydrated
            && self.paths == other.paths
            && self.context == other.context
            && self.quotes == other.quotes
    }

    pub fn is_empty(&self) -> bool {
        self.entry.text.trim().is_empty()
            && self.files.is_empty()
            && self.dehydrated.is_empty()
            && self.paths.is_empty()
            && self.context.is_empty()
            && self.quotes.is_empty()
    }

    /// A withdrawal can release the last blob reference. Pills follow the new
    /// local identity of the attachment once its bytes belong to this draft.
    pub async fn pin(&mut self, server: &Server) -> Result<(), WireError> {
        let keys: Vec<_> = self.files.iter().map(inline_attachment_key).collect();
        server.pin_files(&mut self.files, None).await?;
        for (key, file) in keys.into_iter().zip(&self.files) {
            let old = format!("attachment:{key}");
            for (_, pill) in &mut self.entry.pills {
                if *pill == old { *pill = format!("attachment:{}", inline_attachment_key(file)); }
            }
        }
        Ok(())
    }

    pub(super) fn append(&mut self, other: SavedDraft) {
        if !self.entry.text.is_empty() && !other.entry.text.is_empty() {
            self.entry.text.push_str("\n\n");
        }
        let offset = self.entry.text.len();
        self.entry.text.push_str(&other.entry.text);
        self.entry.pills.extend(other.entry.pills.into_iter().map(|(r, key)| (offset + r.start..offset + r.end, key)));
        self.caret = self.entry.text.len();
        self.files.extend(other.files);
        self.paths.extend(other.paths);
        self.context.extend(other.context);
        self.quotes.extend(other.quotes);
    }
}
