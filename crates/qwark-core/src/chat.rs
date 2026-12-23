use std::sync::Arc;

use serde::Serialize;
use tokio::sync::{mpsc, watch};

use async_trait::async_trait;
use thiserror::Error;

use crate::storage::{AppStorage, Conversation, Message, ModelRecord, StorageError};

const MAX_CONTEXT_MESSAGES: usize = 64;
const MAX_CONTEXT_TOKENS_ESTIMATE: usize = 32 * 1024;
const MAX_CONTEXT_BYTES: usize = 2 * 1024 * 1024;

/// A provider that generates one assistant response from a managed model and
/// a bounded conversation context. Implementations must not mutate storage.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatStreamEvent {
    Token { content: String },
    Done { message: Message },
    Error { message: String },
    Cancelled,
}

#[async_trait]
pub trait InferenceBackend: Send + Sync {
    async fn generate(
        &self,
        model: &ModelRecord,
        context: &[Message],
        events: Option<mpsc::Sender<ChatStreamEvent>>,
    ) -> Result<String, String>;
}

#[derive(Debug, Error)]
pub enum ChatError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("conversation '{0}' was not found")]
    ConversationNotFound(String),
    #[error("model '{0}' was not found in the managed catalogue")]
    ModelNotFound(String),
    #[error("inference backend failed: {0}")]
    Backend(String),
    #[error("chat storage worker failed: {0}")]
    Worker(#[from] tokio::task::JoinError),
    #[error("generation was cancelled")]
    Cancelled,
}

/// Coordinates persistent conversation history with a pluggable inference
/// backend. The Core remains responsible for model selection and persistence;
/// the backend only receives a catalogue record and bounded message context.
pub struct ChatService {
    storage: AppStorage,
    backend: Arc<dyn InferenceBackend>,
}

impl ChatService {
    pub fn new(storage: AppStorage, backend: Arc<dyn InferenceBackend>) -> Self {
        Self { storage, backend }
    }

    /// Construct a chat service that resolves each model's active, Core-managed
    /// inference endpoint at request time.
    #[allow(dead_code)]
    pub(crate) fn with_managed_inference(
        storage: AppStorage,
        controller: Arc<crate::controller::RuntimeController>,
    ) -> Self {
        Self::new(
            storage,
            Arc::new(crate::inference_http::ManagedLocalOpenAiBackend::new(
                controller,
            )),
        )
    }

    pub fn create_conversation(&self, title: &str) -> Result<Conversation, ChatError> {
        Ok(self.storage.create_conversation(title)?)
    }

    pub fn create_conversation_owned_by(
        &self,
        username: &str,
        title: &str,
    ) -> Result<Conversation, ChatError> {
        Ok(self.storage.create_conversation_owned_by(username, title)?)
    }

    pub fn delete_conversations_owned_by(&self, username: &str) -> Result<usize, ChatError> {
        Ok(self.storage.delete_conversations_owned_by(username)?)
    }

    pub fn list_conversations_visible_to(
        &self,
        username: &str,
        is_owner: bool,
    ) -> Result<Vec<Conversation>, ChatError> {
        Ok(self
            .storage
            .list_conversations_visible_to(username, is_owner)?)
    }

    pub fn conversation_visible_to(
        &self,
        conversation_id: &str,
        username: &str,
        is_owner: bool,
    ) -> Result<bool, ChatError> {
        Ok(self
            .storage
            .conversation_visible_to(conversation_id, username, is_owner)?)
    }

    pub fn list_conversations(&self) -> Result<Vec<Conversation>, ChatError> {
        Ok(self.storage.list_conversations()?)
    }

    pub fn get_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<(Conversation, Vec<Message>)>, ChatError> {
        Ok(self.storage.get_conversation(conversation_id)?)
    }

    pub fn rename_conversation(
        &self,
        conversation_id: &str,
        title: &str,
    ) -> Result<bool, ChatError> {
        Ok(self.storage.rename_conversation(conversation_id, title)?)
    }

    pub fn delete_conversation(&self, conversation_id: &str) -> Result<bool, ChatError> {
        Ok(self.storage.delete_conversation(conversation_id)?)
    }

    /// Persist the user turn before invoking inference. If generation fails,
    /// the user message remains in history so the failure is recoverable and
    /// the user does not lose their input.
    pub async fn send_message(
        &self,
        conversation_id: &str,
        model_id: &str,
        content: &str,
    ) -> Result<Message, ChatError> {
        self.send_message_with_events(conversation_id, model_id, content, None, None)
            .await
    }

    pub async fn send_message_with_events(
        &self,
        conversation_id: &str,
        model_id: &str,
        content: &str,
        events: Option<mpsc::Sender<ChatStreamEvent>>,
        cancellation: Option<watch::Receiver<bool>>,
    ) -> Result<Message, ChatError> {
        self.send_message_with_context(
            conversation_id,
            model_id,
            content,
            None,
            events,
            cancellation,
        )
        .await
    }

    /// Like [`Self::send_message_with_events`], with optional transient system
    /// context (for example retrieved library passages). The context is given
    /// to the model for this turn only and is never stored in the conversation.
    pub async fn send_message_with_context(
        &self,
        conversation_id: &str,
        model_id: &str,
        content: &str,
        extra_system_context: Option<String>,
        events: Option<mpsc::Sender<ChatStreamEvent>>,
        mut cancellation: Option<watch::Receiver<bool>>,
    ) -> Result<Message, ChatError> {
        let storage = self.storage.clone();
        let conversation_id_for_context = conversation_id.to_owned();
        let conversation_id_owned = conversation_id.to_owned();
        let model_id_owned = model_id.to_owned();
        let content_owned = content.to_owned();

        // SQLite is synchronous. Keep database work off Tokio's async workers,
        // and fetch only the recent bounded context instead of the full history.
        let (model, context) = tokio::task::spawn_blocking(move || {
            if storage
                .get_conversation_metadata(&conversation_id_owned)?
                .is_none()
            {
                return Err(ChatError::ConversationNotFound(
                    conversation_id_owned.clone(),
                ));
            }
            let model = storage
                .get_model(&model_id_owned)?
                .ok_or_else(|| ChatError::ModelNotFound(model_id_owned.clone()))?;
            storage.append_message(&conversation_id_owned, "user", &content_owned)?;
            let history = storage.get_recent_messages(
                &conversation_id_owned,
                MAX_CONTEXT_MESSAGES,
                MAX_CONTEXT_BYTES,
            )?;
            let mut context = bounded_context(&history);
            if let Some(extra) = extra_system_context {
                context.insert(
                    0,
                    Message {
                        id: String::new(),
                        conversation_id: conversation_id_for_context,
                        sequence: 0,
                        role: "system".into(),
                        content: extra,
                        created_at: String::new(),
                    },
                );
            }
            Ok::<_, ChatError>((model, context))
        })
        .await??;

        // Dropping the SSE receiver (for example, when the UI disconnects)
        // or explicitly cancelling the request drops the inference future.
        // reqwest then aborts the in-flight response stream instead of keeping
        // a GPU generation running with nobody consuming its output.
        let generation = self.backend.generate(&model, &context, events.clone());
        tokio::pin!(generation);
        let response = match (events.as_ref(), cancellation.as_mut()) {
            (Some(events), Some(cancellation)) => tokio::select! {
                result = &mut generation => result.map_err(ChatError::Backend)?,
                _ = events.closed() => return Err(ChatError::Cancelled),
                _ = wait_for_cancellation(cancellation) => {
                    let _ = events.try_send(ChatStreamEvent::Cancelled);
                    return Err(ChatError::Cancelled);
                }
            },
            (Some(events), None) => tokio::select! {
                result = &mut generation => result.map_err(ChatError::Backend)?,
                _ = events.closed() => return Err(ChatError::Cancelled),
            },
            (None, Some(cancellation)) => tokio::select! {
                result = &mut generation => result.map_err(ChatError::Backend)?,
                _ = wait_for_cancellation(cancellation) => return Err(ChatError::Cancelled),
            },
            (None, None) => generation.await.map_err(ChatError::Backend)?,
        };

        let storage = self.storage.clone();
        let conversation_id = conversation_id.to_owned();
        let message = tokio::task::spawn_blocking(move || {
            storage.append_message(&conversation_id, "assistant", &response)
        })
        .await??;
        if let Some(events) = events {
            let _ = events
                .send(ChatStreamEvent::Done {
                    message: message.clone(),
                })
                .await;
        }
        Ok(message)
    }
}

async fn wait_for_cancellation(cancellation: &mut watch::Receiver<bool>) {
    loop {
        if *cancellation.borrow() {
            return;
        }
        if cancellation.changed().await.is_err() {
            return;
        }
    }
}

fn bounded_context(history: &[Message]) -> Vec<Message> {
    let mut selected = Vec::new();
    let mut bytes = 0usize;
    let mut estimated_tokens = 0usize;

    for message in history.iter().rev().take(MAX_CONTEXT_MESSAGES) {
        let message_bytes = message.content.len();
        // Conservative heuristic (roughly four UTF-8 bytes per token); the
        // backend still enforces the model's actual n_ctx limit.
        let message_tokens = message.content.chars().count().saturating_add(3) / 4;
        if !selected.is_empty()
            && (bytes.saturating_add(message_bytes) > MAX_CONTEXT_BYTES
                || estimated_tokens.saturating_add(message_tokens) > MAX_CONTEXT_TOKENS_ESTIMATE)
        {
            break;
        }
        selected.push(message.clone());
        bytes = bytes.saturating_add(message_bytes);
        estimated_tokens = estimated_tokens.saturating_add(message_tokens);
    }

    selected.reverse();
    selected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{AppPaths, ModelRecord};
    use std::{fs, path::PathBuf, sync::Mutex, time::SystemTime};

    struct EchoBackend {
        received: Mutex<Vec<Message>>,
    }

    #[async_trait]
    impl InferenceBackend for EchoBackend {
        async fn generate(
            &self,
            _model: &ModelRecord,
            context: &[Message],
            _events: Option<mpsc::Sender<ChatStreamEvent>>,
        ) -> Result<String, String> {
            *self.received.lock().unwrap() = context.to_vec();
            context
                .iter()
                .rev()
                .find(|message| message.role == "user")
                .map(|message| format!("Echo: {}", message.content))
                .ok_or_else(|| "no user message in context".into())
        }
    }

    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("qwark-chat-{}-{nonce}", std::process::id()))
    }

    fn service() -> (ChatService, Arc<EchoBackend>, PathBuf) {
        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        storage
            .upsert_model(&ModelRecord {
                id: "test-model".into(),
                name: "Test model".into(),
                format: "gguf".into(),
                relative_path: "test-model.gguf".into(),
                size_bytes: 32,
                sha256: Some("a".repeat(64)),
                license: None,
                created_at: String::new(),
            })
            .unwrap();
        let backend = Arc::new(EchoBackend {
            received: Mutex::new(Vec::new()),
        });
        let service = ChatService::new(storage, backend.clone());
        (service, backend, root)
    }

    #[tokio::test]
    async fn persists_user_and_assistant_turns() {
        let (service, backend, root) = service();
        let conversation = service.create_conversation("Test chat").unwrap();

        let response = service
            .send_message(&conversation.id, "test-model", "hello")
            .await
            .unwrap();

        assert_eq!(response.role, "assistant");
        assert_eq!(response.content, "Echo: hello");
        let (_, history) = service.get_conversation(&conversation.id).unwrap().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].role, "user");
        assert_eq!(history[1].role, "assistant");
        assert_eq!(backend.received.lock().unwrap().len(), 1);

        drop(service);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn rejects_unknown_models_before_persisting_a_user_turn() {
        let (service, _, root) = service();
        let conversation = service.create_conversation("Test chat").unwrap();

        let error = service
            .send_message(&conversation.id, "missing-model", "hello")
            .await
            .unwrap_err();
        assert!(matches!(error, ChatError::ModelNotFound(_)));
        let (_, history) = service.get_conversation(&conversation.id).unwrap().unwrap();
        assert!(history.is_empty());

        drop(service);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn keeps_user_input_when_backend_fails() {
        struct FailingBackend;

        #[async_trait]
        impl InferenceBackend for FailingBackend {
            async fn generate(
                &self,
                _model: &ModelRecord,
                _context: &[Message],
                _events: Option<mpsc::Sender<ChatStreamEvent>>,
            ) -> Result<String, String> {
                Err("backend offline".into())
            }
        }

        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        storage
            .upsert_model(&ModelRecord {
                id: "test-model".into(),
                name: "Test model".into(),
                format: "gguf".into(),
                relative_path: "test-model.gguf".into(),
                size_bytes: 32,
                sha256: None,
                license: None,
                created_at: String::new(),
            })
            .unwrap();
        let service = ChatService::new(storage, Arc::new(FailingBackend));
        let conversation = service.create_conversation("Test chat").unwrap();

        assert!(matches!(
            service
                .send_message(&conversation.id, "test-model", "keep this")
                .await,
            Err(ChatError::Backend(_))
        ));
        let (_, history) = service.get_conversation(&conversation.id).unwrap().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content, "keep this");

        drop(service);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn cancellation_stops_generation_without_persisting_an_assistant_turn() {
        struct WaitingBackend;

        #[async_trait]
        impl InferenceBackend for WaitingBackend {
            async fn generate(
                &self,
                _model: &ModelRecord,
                _context: &[Message],
                _events: Option<mpsc::Sender<ChatStreamEvent>>,
            ) -> Result<String, String> {
                std::future::pending().await
            }
        }

        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        storage
            .upsert_model(&ModelRecord {
                id: "test-model".into(),
                name: "Test model".into(),
                format: "gguf".into(),
                relative_path: "test-model.gguf".into(),
                size_bytes: 32,
                sha256: Some("a".repeat(64)),
                license: None,
                created_at: String::new(),
            })
            .unwrap();
        let verification_storage = storage.clone();
        let service = ChatService::new(storage, Arc::new(WaitingBackend));
        let conversation = service.create_conversation("Cancellation").unwrap();
        let conversation_id = conversation.id.clone();
        let (events_tx, mut events_rx) = mpsc::channel(4);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            service
                .send_message_with_events(
                    &conversation_id,
                    "test-model",
                    "stop this generation",
                    Some(events_tx),
                    Some(cancel_rx),
                )
                .await
        });

        cancel_tx.send(true).unwrap();
        assert!(matches!(task.await.unwrap(), Err(ChatError::Cancelled)));
        assert!(matches!(
            events_rx.recv().await,
            Some(ChatStreamEvent::Cancelled)
        ));
        let (_, history) = verification_storage
            .get_conversation(&conversation.id)
            .unwrap()
            .unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].role, "user");

        drop(cancel_tx);
        drop(verification_storage);
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn disconnecting_the_event_receiver_cancels_backend_generation() {
        struct WaitingBackend {
            started: Arc<tokio::sync::Notify>,
        }

        #[async_trait]
        impl InferenceBackend for WaitingBackend {
            async fn generate(
                &self,
                _model: &ModelRecord,
                _context: &[Message],
                _events: Option<mpsc::Sender<ChatStreamEvent>>,
            ) -> Result<String, String> {
                self.started.notify_one();
                std::future::pending().await
            }
        }

        let root = temp_root();
        let paths = AppPaths::under(root.join("app")).unwrap();
        let storage = AppStorage::open(&paths).unwrap();
        storage
            .upsert_model(&ModelRecord {
                id: "test-model".into(),
                name: "Test model".into(),
                format: "gguf".into(),
                relative_path: "test-model.gguf".into(),
                size_bytes: 32,
                sha256: Some("a".repeat(64)),
                license: None,
                created_at: String::new(),
            })
            .unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let service = ChatService::new(
            storage,
            Arc::new(WaitingBackend {
                started: Arc::clone(&started),
            }),
        );
        let conversation = service.create_conversation("Disconnect").unwrap();
        let (events_tx, events_rx) = mpsc::channel(4);
        let task = tokio::spawn(async move {
            service
                .send_message_with_events(
                    &conversation.id,
                    "test-model",
                    "disconnect this generation",
                    Some(events_tx),
                    None,
                )
                .await
        });

        started.notified().await;
        drop(events_rx);
        assert!(matches!(task.await.unwrap(), Err(ChatError::Cancelled)));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn context_is_bounded_by_count_bytes_and_estimated_tokens() {
        let messages: Vec<Message> = (0..70)
            .map(|index| Message {
                id: index.to_string(),
                conversation_id: "conversation".into(),
                sequence: index + 1,
                role: "user".into(),
                content: "x".repeat(40_000),
                created_at: String::new(),
            })
            .collect();

        let context = bounded_context(&messages);
        assert!(context.len() <= MAX_CONTEXT_MESSAGES);
        assert!(
            context
                .iter()
                .map(|message| message.content.len())
                .sum::<usize>()
                <= MAX_CONTEXT_BYTES
        );
        assert_eq!(context.last().unwrap().id, "69");
    }
}
