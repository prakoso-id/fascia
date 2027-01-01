pub mod impact;
pub mod map;
pub mod query;

pub use impact::{ImpactEntry, ImpactOptions, ImpactReport, analyze_impact};
pub use map::{CognitiveMap, MapEdge, MapHub, MapNode, MapOptions, build_map};
pub use query::{QueryEdge, QueryNode, QueryOptions, QueryResult, QuerySymbol, query_graph};

pub(crate) fn normalize_rel_path(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    while let Some(stripped) = s.strip_prefix("./") {
        s = stripped.to_string();
    }
    s.trim_end_matches('/').to_string()
}
