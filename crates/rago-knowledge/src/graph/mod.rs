pub mod extract;
#[cfg(feature = "neo4j")]
pub mod neo4j;
pub mod query;
pub mod schema;
pub mod store;

pub use extract::{
    CompositeGraphExtractor, CrossDocCitationExtractor, GraphExtractor, LlmEntityRelationExtractor,
    RulePattern, RulePatternEntityExtractor, TocHierarchyExtractor,
};
#[cfg(feature = "neo4j")]
pub use neo4j::{Neo4jGraphStore, compile_neo4j_filter};
pub use query::{
    GlobalCommunityQuery, GraphQueryMode, GraphQueryRequest, GraphQueryResult, LocalKHopQuery,
    PathFindingQuery, StructuralImpactQuery,
};
pub use schema::{
    GraphEdge, GraphNode, GraphNodeKind, GraphPath, GraphRelation, GraphSubgraph, OntologySpec,
};
#[cfg(feature = "pgvector")]
pub use store::PostgresGraphStore;
#[cfg(feature = "sqlite")]
pub use store::SqliteGraphStore;
pub use store::{InMemoryGraphStore, KnowledgeGraphStore};
