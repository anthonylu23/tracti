//! Bound traversal, payload size and content I/O independently.
use anyhow::Result;
use tracti_model::jobs::*;

const MAX_VISITS: usize = 4096;
const MAX_FILE_BYTES: u64 = 8 << 20;
const MAX_HASH_BYTES: u64 = 32 << 20;

pub(crate) struct Listing {
    manifest: OutputManifest,
    visits: usize,
    remaining: usize,
    hash_bytes: u64,
}

impl Listing {
    pub fn new(attempt: AttemptId) -> Self {
        Self {
            manifest: OutputManifest {
                attempt,
                files: Vec::new(),
                truncated: false,
            },
            visits: MAX_VISITS,
            // Reserve room for the envelope, ids and truncation flag.
            remaining: MAX_FRAME_BYTES - 256,
            hash_bytes: MAX_HASH_BYTES,
        }
    }

    pub fn visit(&mut self) -> bool {
        if self.visits == 0 {
            self.manifest.truncated = true;
            return false;
        }
        self.visits -= 1;
        true
    }

    pub fn add(
        &mut self,
        path: OutputPath,
        size: u64,
        hash: impl FnOnce() -> Result<String>,
    ) -> Result<bool> {
        let sha256 = if size <= MAX_FILE_BYTES && size <= self.hash_bytes {
            self.hash_bytes -= size;
            Some(hash()?)
        } else {
            None
        };
        let entry = OutputFile { path, size, sha256 };
        let Some(left) = self
            .remaining
            .checked_sub(serde_json::to_vec(&entry)?.len() + 1)
        else {
            self.manifest.truncated = true;
            return Ok(false);
        };
        self.remaining = left;
        self.manifest.files.push(entry);
        Ok(true)
    }

    pub fn finish(mut self) -> AgentReply {
        self.manifest.files.sort_by(|a, b| a.path.cmp(&b.path));
        AgentReply::OutputManifest(self.manifest)
    }
}
