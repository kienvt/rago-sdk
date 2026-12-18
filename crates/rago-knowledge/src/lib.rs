#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod chunker;
pub mod embedder;
#[cfg(feature = "pgvector")]
pub mod pgvector;
#[cfg(feature = "qdrant")]
pub mod qdrant;
pub mod rag;
pub mod store;

pub use chunker::{Document, DocumentChunk, StructuralChunker};
pub use embedder::LocalHashEmbedder;
#[cfg(feature = "pgvector")]
pub use pgvector::{CompiledPgFilter, PgBindValue, PgVectorStore, compile_pg_filter};
#[cfg(feature = "qdrant")]
pub use qdrant::{QdrantStore, compile_qdrant_filter};
pub use rag::{KnowledgeBase, SearchKnowledgeTool};
pub use store::{
    InMemoryVectorStore, SearchHit, VectorRecord, VectorStore, cosine_similarity,
    matches_metadata_filter,
};
