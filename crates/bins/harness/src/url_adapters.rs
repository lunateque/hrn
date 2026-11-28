//! Adapters bridging pure `hrn-harness` URL scheme ports (`out://`, `attachment://`) to real
//! edge crates (`hrn-edge-tools`, tokio runtime).

use hrn_edge_tools::DiskAttachmentStore;
use hrn_harness::{AttachmentEntry, AttachmentStore, EventEmitter};
use hrn_kernel::{AgentEvent, EventSink, HrnError, ImageAttachment, Result};
use std::path::PathBuf;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use tokio::runtime::{Handle, RuntimeFlavor};

/// Maximum number of attached images materialized in a single turn.
const MAX_ATTACHMENTS_PER_TURN: usize = 16;

/// Event emitter for [`hrn_harness::OutScheme`] that delivers `AgentEvent::AssistantNote` cleanly
/// for both synchronous (`TuiSink`, `ConsoleSink`) and async (`rpc`, `acp`) event sinks.
pub(crate) fn out_event_emitter() -> EventEmitter {
    Arc::new(|sink: &Arc<dyn EventSink>, event: AgentEvent| {
        let mut fut = sink.emit(event);
        let mut cx = Context::from_waker(Waker::noop());
        if matches!(fut.as_mut().poll(&mut cx), Poll::Ready(_)) {
            return Ok(());
        }
        match Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
                let _ = hrn_edge_rt::block_on_safe(Some(&handle), async move {
                    Ok::<_, HrnError>(fut.await)
                })?;
                Ok(())
            }
            Ok(handle) => {
                drop(handle.spawn(fut));
                Ok(())
            }
            Err(_) => {
                let _ =
                    hrn_edge_rt::block_on_safe(None, async move { Ok::<_, HrnError>(fut.await) })?;
                Ok(())
            }
        }
    })
}

/// Adapter exposing [`DiskAttachmentStore`] through `hrn-harness`'s [`AttachmentStore`] port.
pub(crate) struct DiskAttachmentAdapter {
    store: Arc<DiskAttachmentStore>,
}

impl DiskAttachmentAdapter {
    pub(crate) fn new(store: Arc<DiskAttachmentStore>) -> Self {
        Self { store }
    }
}

impl AttachmentStore for DiskAttachmentAdapter {
    fn list(&self, root_session_id: &str) -> Result<Vec<AttachmentEntry>> {
        let rows = self.store.list(root_session_id)?;
        Ok(rows
            .into_iter()
            .map(|(name, size_bytes)| AttachmentEntry { name, size_bytes })
            .collect())
    }

    fn resolve(&self, root_session_id: &str, name: &str) -> Result<PathBuf> {
        self.store.resolve(root_session_id, name)
    }
}

/// Materialize user-submitted `images` into the session's attachment directory and append
/// `attachment://<n>-<name>` references to `prompt` so the model can re-read them via `read`.
pub(crate) fn materialize_prompt_images(
    store: &DiskAttachmentStore,
    root_session_id: &str,
    prompt: &str,
    images: &[ImageAttachment],
) -> String {
    if images.is_empty() {
        return prompt.to_owned();
    }
    let mut refs = Vec::new();
    for image in images.iter().take(MAX_ATTACHMENTS_PER_TURN) {
        if let Ok(key) = store.store_image(root_session_id, image) {
            refs.push(format!("attachment://{key}"));
        }
    }
    if refs.is_empty() {
        return prompt.to_owned();
    }
    if prompt.trim().is_empty() {
        format!("[Attachments: {}]", refs.join(", "))
    } else {
        format!("{prompt}\n\n[Attachments: {}]", refs.join(", "))
    }
}
