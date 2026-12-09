//! Read-only compatibility adapter for the existing Python MAI memory.sqlite3.
//! This module never migrates, initializes, or changes the user's database.
//! Only the authenticated owner's fact/utterance nodes are observable.
use crate::{
    working_memory::{MemoryEdge, MemoryNode, WorkingGraph},
    Registry, Tool, ToolSchema,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone)]
pub struct NativeMemory {
    file: Arc<PathBuf>,
    owner: Arc<String>,
}
impl NativeMemory {
    pub fn new(file: impl AsRef<Path>, owner: impl Into<String>) -> Result<Self, String> {
        let owner = owner.into();
        if owner.trim().is_empty() {
            return Err("memory owner is required".into());
        }
        let file = std::fs::canonicalize(file).map_err(|e| format!("memory database: {e}"))?;
        if !file.is_file() {
            return Err("memory database is not a file".into());
        }
        let this = Self {
            file: Arc::new(file),
            owner: Arc::new(owner),
        };
        // Refuse to silently treat a nonexistent or non-MAI sqlite DB as empty memory.
        this.open()?;
        Ok(this)
    }
    fn open(&self) -> Result<Connection, String> {
        let connection = Connection::open_with_flags(
            self.file.as_path(),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| format!("read-only memory open: {e}"))?;
        connection
            .busy_timeout(Duration::from_secs(3))
            .map_err(|e| e.to_string())?;
        let known:i64=connection.query_row("SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ('nodes','edges','user_anchors','memory_concept_exact')",[],|r|r.get(0))
            .map_err(|e|e.to_string())?;
        if known != 4 {
            return Err("unsupported MAI memory schema; refusing to invent results".into());
        }
        Ok(connection)
    }
    pub fn search(&self, input: &Value) -> Result<Value, String> {
        self.lookup(input).map(|recall| recall.output)
    }
    fn lookup(&self, input: &Value) -> Result<Recall, String> {
        let obj = input
            .as_object()
            .ok_or("memory_search arguments must be an object")?;
        if obj
            .keys()
            .any(|k| !["query", "keyword", "node_id", "limit"].contains(&k.as_str()))
        {
            return Err("unknown memory_search parameter".into());
        }
        let query = string_param(input, "query")?;
        let keyword = string_param(input, "keyword")?;
        if query.is_some() && keyword.is_some() {
            return Err("query and keyword cannot be combined".into());
        }
        let node_id = integer_param(input, "node_id")?;
        let limit = integer_param(input, "limit")?;
        if let Some(value) = limit {
            if !(1..=50).contains(&value) {
                return Err("memory search limit must be 1..50".into());
            }
        }
        if let Some(id) = node_id {
            if id < 1 || query.is_some() || keyword.is_some() || limit.is_some() {
                return Err("node_id cannot combine with other selectors".into());
            }
            let mut db = self.open()?;
            let snapshot = db.transaction().map_err(|e| e.to_string())?;
            let graph = self.expand(&snapshot, id)?;
            return Ok(Recall::from_graph(graph));
        }
        let db = self.open()?;
        if let Some(text) = query.or(keyword) {
            if text.trim().is_empty() {
                return Err("query must not be empty".into());
            }
            let expr = parse_boolean(text)?;
            return self.recall_expression(&expr, limit.unwrap_or(50) as usize);
        }
        let limit = limit.ok_or("limit required for recent overview")?;
        let anchor:Option<(i64,String,String)>=db.query_row(
            "SELECT n.id,n.canonical_text,n.payload_json FROM user_anchors a JOIN nodes n ON n.id=a.node_id WHERE a.user_id=?1",
            params![self.owner.as_str()],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
            .optional().map_err(|e|e.to_string())?;
        let Some((anchor_id, anchor_text, payload)) = anchor else {
            return Ok(Recall::overview(json!({"user_anchor":null,"memories":[]})));
        };
        // The mapped anchor is itself authenticated before returning metadata.
        owned_anchor(&db, self.owner.as_str())?;
        let mut stmt=db.prepare(
            "SELECT n.id,n.node_type,n.canonical_text,n.payload_json,n.created_at,n.last_seen_at
             FROM edges e JOIN nodes n ON n.id=e.to_node_id
             WHERE e.from_node_id=?1 AND e.relation IN ('spoke','asserted_fact')
             AND n.node_type IN ('fact','utterance')
             AND json_extract(n.payload_json,'$.user_id')=?2
             ORDER BY n.last_seen_at DESC,n.id DESC LIMIT ?3"
        ).map_err(|e|e.to_string())?;
        let rows = stmt
            .query_map(params![anchor_id, self.owner.as_str(), limit], |r| {
                let payload: String = r.get(3)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    payload,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        let mut memories = Vec::new();
        for row in rows {
            let (id, kind, text, payload, created, seen) = row.map_err(|e| e.to_string())?;
            memories.push(
                json!({"id":id,"type":kind,"text":text,"payload":parse_payload(&payload)?,
                "created_at":created,"last_seen_at":seen}),
            );
        }
        Ok(Recall::overview(
            json!({"user_anchor":{"id":anchor_id,"type":"anchor","text":anchor_text,
            "payload":parse_payload(&payload)?},"memories":memories}),
        ))
    }
    fn recall_expression(&self, expr: &Expr, limit: usize) -> Result<Recall, String> {
        let mut db = self.open()?;
        let snapshot = db.transaction().map_err(|e| e.to_string())?;
        let anchor = owned_anchor(&snapshot, self.owner.as_str())?;
        let matched = ranked_matches(&snapshot, self.owner.as_str(), expr)?;
        let mut graph = WorkingGraph::default();
        for id in matched.into_iter().take(limit) {
            if let Some(path) = owned_path(&snapshot, self.owner.as_str(), id, anchor.id)? {
                graph.merge(path);
            }
        }
        Ok(Recall::from_graph(graph))
    }
    fn expand(&self, db: &Connection, id: i64) -> Result<WorkingGraph, String> {
        let anchor = owned_anchor(db, self.owner.as_str())?;
        let center = load_visible(db, self.owner.as_str(), id)?
            .filter(|node| {
                node.id == anchor.id || matches!(node.node_type.as_str(), "fact" | "utterance")
            })
            .ok_or("memory node does not belong to the current user")?;
        let mut graph = WorkingGraph::default();
        graph.insert_node(center);
        if id == anchor.id {
            // Match Python's bounded anchor context: repeated Facts first,
            // then recency. Raw utterances are not anchor-context candidates.
            let mut stmt = db
                .prepare(
                    "SELECT n.id FROM edges e JOIN nodes n ON n.id=e.to_node_id
                 WHERE e.from_node_id=?1 AND e.relation='asserted_fact'
                 AND n.node_type='fact' AND json_extract(n.payload_json,'$.user_id')=?2
                 ORDER BY n.occurrence_count DESC,n.last_seen_at DESC,n.id DESC LIMIT 5",
                )
                .map_err(|e| e.to_string())?;
            let ids = stmt
                .query_map(params![id, self.owner.as_str()], |r| r.get::<_, i64>(0))
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            for node_id in ids {
                if let Some(path) = owned_path(db, self.owner.as_str(), node_id, anchor.id)? {
                    graph.merge(path);
                }
            }
        } else {
            for edge in incident_edges(db, id)? {
                let neighbor_id = if edge.from_node_id == id {
                    edge.to_node_id
                } else {
                    edge.from_node_id
                };
                if let Some(node) = load_visible(db, self.owner.as_str(), neighbor_id)? {
                    graph.insert_node(node);
                    graph.insert_edge(edge);
                    if let Some(path) = owned_path(db, self.owner.as_str(), neighbor_id, anchor.id)?
                    {
                        graph.merge(path);
                    }
                }
            }
        }
        graph.mark_expanded(id);
        Ok(graph)
    }
}

struct Recall {
    output: Value,
    graph: WorkingGraph,
}
impl Recall {
    fn from_graph(graph: WorkingGraph) -> Self {
        Self {
            output: graph.model_snapshot(),
            graph,
        }
    }
    fn overview(output: Value) -> Self {
        // Python overview is a bounded inspection, not graph expansion.
        Self {
            output,
            graph: WorkingGraph::default(),
        }
    }
}

fn load_visible(db: &Connection, owner: &str, id: i64) -> Result<Option<MemoryNode>, String> {
    let row: Option<(String, String, String, i64, String)> = db.query_row(
        "SELECT n.node_type,n.canonical_text,n.payload_json,n.occurrence_count,n.created_at
         FROM nodes n WHERE n.id=?1 AND (n.node_type='concept' OR
             (n.node_type IN ('fact','utterance') AND json_extract(n.payload_json,'$.user_id')=?2) OR
             (n.node_type='anchor' AND json_extract(n.payload_json,'$.user_id')=?2 AND
                 EXISTS(SELECT 1 FROM user_anchors a WHERE a.user_id=?2 AND a.node_id=n.id)))",
        params![id, owner], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))
    ).optional().map_err(|e| e.to_string())?;
    row.map(|(node_type, text, payload, occurrence_count, created_at)| {
        Ok(MemoryNode {
            id,
            node_type,
            text,
            payload: parse_payload(&payload)?,
            occurrence_count,
            created_at,
        })
    })
    .transpose()
}
fn owned_anchor(db: &Connection, owner: &str) -> Result<MemoryNode, String> {
    let id: i64 = db
        .query_row(
            "SELECT node_id FROM user_anchors WHERE user_id=?1",
            [owner],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or("user memory anchor does not exist")?;
    load_visible(db, owner, id)?
        .filter(|n| n.node_type == "anchor")
        .ok_or_else(|| "memory anchor owner mismatch".into())
}
fn incident_edges(db: &Connection, id: i64) -> Result<Vec<MemoryEdge>, String> {
    let mut stmt = db
        .prepare(
            "SELECT id,from_node_id,to_node_id,relation,provenance,created_at FROM edges
         WHERE from_node_id=?1 OR to_node_id=?1 ORDER BY id",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([id], |r| {
            Ok(MemoryEdge {
                id: r.get(0)?,
                from_node_id: r.get(1)?,
                to_node_id: r.get(2)?,
                relation: r.get(3)?,
                provenance: r.get(4)?,
                created_at: r.get(5)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())
}
fn owned_path(
    db: &Connection,
    owner: &str,
    start: i64,
    anchor: i64,
) -> Result<Option<WorkingGraph>, String> {
    let mut queue = VecDeque::from([start]);
    let mut previous = BTreeMap::from([(start, None)]);
    while let Some(current) = queue.pop_front() {
        if current == anchor {
            break;
        }
        for edge in incident_edges(db, current)? {
            let neighbor = if edge.from_node_id == current {
                edge.to_node_id
            } else {
                edge.from_node_id
            };
            if previous.contains_key(&neighbor) || load_visible(db, owner, neighbor)?.is_none() {
                continue;
            }
            previous.insert(neighbor, Some((current, edge)));
            queue.push_back(neighbor);
        }
    }
    if !previous.contains_key(&anchor) {
        return Ok(None);
    }
    let mut nodes = vec![anchor];
    let mut edges = Vec::new();
    let mut cursor = anchor;
    while cursor != start {
        let (parent, edge) = previous[&cursor].as_ref().ok_or("invalid memory path")?;
        nodes.push(*parent);
        edges.push(edge.clone());
        cursor = *parent;
    }
    let mut graph = WorkingGraph::default();
    for id in nodes.into_iter().rev() {
        if let Some(node) = load_visible(db, owner, id)? {
            if node.node_type != "concept" {
                graph.insert_node(node);
            }
        }
    }
    for edge in edges.into_iter().rev() {
        // Query recall retains content paths only, like Python _content_only.
        let from = load_visible(db, owner, edge.from_node_id)?;
        let to = load_visible(db, owner, edge.to_node_id)?;
        if from.is_some_and(|n| n.node_type != "concept")
            && to.is_some_and(|n| n.node_type != "concept")
        {
            graph.insert_edge(edge);
        }
    }
    Ok(Some(graph))
}

fn parse_payload(text: &str) -> Result<Value, String> {
    let value: Value =
        serde_json::from_str(text).map_err(|e| format!("invalid saved payload: {e}"))?;
    if !value.is_object() {
        return Err("memory payload must be an object".into());
    }
    Ok(value)
}
fn string_param<'a>(v: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.as_str())),
        _ => Err(format!("{key} must be a string")),
    }
}
fn integer_param(v: &Value, key: &str) -> Result<Option<i64>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| format!("{key} must be integer"))
            .map(Some),
        _ => Err(format!("{key} must be integer")),
    }
}
#[derive(Debug)]
enum Expr {
    Term(String),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}
#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Term(String),
    Not,
    And,
    Or,
    L,
    R,
}
fn lex(source: &str) -> Result<Vec<Tok>, String> {
    if source.chars().count() > 4096 {
        return Err("memory query exceeds 4096 chars".into());
    }
    let mut iter = source.chars().peekable();
    let mut words = Vec::new();
    while let Some(ch) = iter.next() {
        if ch.is_whitespace() {
            continue;
        }
        match ch {
            '(' => words.push(Tok::L),
            ')' => words.push(Tok::R),
            '&' => words.push(Tok::And),
            '|' => words.push(Tok::Or),
            '!' => words.push(Tok::Not),
            '"' | '\'' => {
                let mut term = String::new();
                let mut closed = false;
                while let Some(c) = iter.next() {
                    if c == ch {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        term.push(iter.next().ok_or("unterminated memory escape")?);
                    } else {
                        term.push(c);
                    }
                }
                if !closed || term.trim().is_empty() {
                    return Err("unterminated or empty quoted term".into());
                }
                words.push(Tok::Term(term.trim().into()));
            }
            _ => {
                let mut term = ch.to_string();
                while let Some(c) = iter.peek() {
                    if c.is_whitespace() || "()&|!\"'".contains(*c) {
                        break;
                    }
                    term.push(*c);
                    iter.next();
                }
                words.push(match term.to_ascii_uppercase().as_str() {
                    "AND" => Tok::And,
                    "OR" => Tok::Or,
                    "NOT" => Tok::Not,
                    _ => Tok::Term(term),
                });
            }
        }
        if words.len() > 192 {
            return Err("memory query has too many tokens".into());
        }
    }
    if words.is_empty() {
        return Err("memory query cannot be empty".into());
    }
    Ok(words)
}
struct Parser {
    tokens: Vec<Tok>,
    position: usize,
    terms: usize,
}
impl Parser {
    fn eat(&mut self, t: &Tok) -> bool {
        if self.tokens.get(self.position) == Some(t) {
            self.position += 1;
            true
        } else {
            false
        }
    }
    fn primary(&mut self, depth: usize) -> Result<Expr, String> {
        if depth > 32 {
            return Err("memory query nesting too deep".into());
        }
        if self.eat(&Tok::L) {
            let value = self.union(depth + 1)?;
            if !self.eat(&Tok::R) {
                return Err("missing memory query closing parenthesis".into());
            }
            return Ok(value);
        }
        if let Some(Tok::Term(value)) = self.tokens.get(self.position) {
            self.terms += 1;
            if self.terms > 64 {
                return Err("too many memory query terms".into());
            }
            let value = value.clone();
            self.position += 1;
            return Ok(Expr::Term(value));
        }
        Err("expected memory search term".into())
    }
    fn negate(&mut self, d: usize) -> Result<Expr, String> {
        if d > 32 {
            return Err("memory query nesting too deep".into());
        }
        if self.eat(&Tok::Not) {
            return Ok(Expr::Not(Box::new(self.negate(d + 1)?)));
        }
        self.primary(d)
    }
    fn intersection(&mut self, d: usize) -> Result<Expr, String> {
        let mut a = self.negate(d)?;
        while self.eat(&Tok::And) {
            a = Expr::And(Box::new(a), Box::new(self.negate(d)?));
        }
        Ok(a)
    }
    fn union(&mut self, d: usize) -> Result<Expr, String> {
        let mut a = self.intersection(d)?;
        while self.eat(&Tok::Or) {
            a = Expr::Or(Box::new(a), Box::new(self.intersection(d)?));
        }
        Ok(a)
    }
}
fn parse_boolean(query: &str) -> Result<Expr, String> {
    let tokens = lex(query)?;
    if !tokens
        .iter()
        .any(|t| matches!(t, Tok::And | Tok::Or | Tok::Not | Tok::L | Tok::R))
    {
        if tokens.len() == 1 {
            if let Tok::Term(v) = &tokens[0] {
                return Ok(Expr::Term(v.clone()));
            }
        }
        if query.contains('"') || query.contains('\'') {
            return Err("multiple quoted terms require AND or OR".into());
        }
        return Ok(Expr::Term(query.trim().into()));
    }
    let mut parser = Parser {
        tokens,
        position: 0,
        terms: 0,
    };
    let value = parser.union(0)?;
    if parser.position != parser.tokens.len() {
        return Err("unexpected memory query token".into());
    }
    Ok(value)
}
fn universe(db: &Connection, owner: &str) -> Result<BTreeSet<i64>, String> {
    let mut stmt = db
        .prepare(
            "SELECT id FROM nodes WHERE node_type IN ('fact','utterance')
        AND json_extract(payload_json,'$.user_id')=?1",
        )
        .map_err(|e| e.to_string())?;
    let matches = stmt
        .query_map(params![owner], |r| r.get::<_, i64>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(matches)
}
// Python's default candidate limit and score ordering: exact (1.0) first,
// followed by lexical matches (0.5 / ordinal) from the FTS5 BM25 query.
const CONCEPT_LIMIT: usize = 12;

fn concept_matches(
    db: &Connection,
    term: &str,
    has_fts: bool,
) -> Result<Vec<(i64, usize)>, String> {
    let mut exact = db
        .prepare_cached("SELECT node_id FROM memory_concept_exact WHERE canonical_text=?1")
        .map_err(|e| e.to_string())?;
    let mut fts = has_fts
        .then(|| {
            db.prepare_cached(
                "SELECT rowid FROM memory_concept_fts WHERE memory_concept_fts MATCH ?1
                 ORDER BY bm25(memory_concept_fts), rowid LIMIT ?2",
            )
        })
        .transpose()
        .map_err(|e| e.to_string())?;
    let mut seen_chunks = HashSet::new();
    let mut candidates = BTreeMap::new();
    for (chunk_order, chunk) in term
        .split_whitespace()
        .filter(|chunk| seen_chunks.insert(*chunk))
        .enumerate()
    {
        let exact_id = exact
            .query_row([chunk], |row| row.get::<_, i64>(0))
            .optional()
            .map_err(|e| e.to_string())?;
        let mut hits: Vec<_> = exact_id.into_iter().collect();
        if let Some(fts) = fts.as_mut() {
            let phrase = format!("\"{}\"", chunk.replace('"', "\"\""));
            let ids = fts
                .query_map(params![phrase, CONCEPT_LIMIT], |row| row.get::<_, i64>(0))
                .map_err(|e| e.to_string())?;
            for id in ids {
                let id = id.map_err(|e| e.to_string())?;
                if Some(id) != exact_id && hits.len() < CONCEPT_LIMIT {
                    hits.push(id);
                }
            }
        }
        for (hit_order, id) in hits.into_iter().enumerate() {
            let rank = hit_order + usize::from(exact_id.is_none());
            let candidate = candidates
                .entry(id)
                .or_insert((rank, hit_order, chunk_order));
            if rank < candidate.0 {
                *candidate = (rank, hit_order, chunk_order);
            }
        }
    }
    let mut ranked: Vec<_> = candidates.into_iter().collect();
    ranked.sort_unstable_by_key(|&(id, candidate)| (candidate, id));
    // Preserve exact-only searches on older databases without an FTS table.
    if has_fts {
        ranked.truncate(CONCEPT_LIMIT);
    }
    Ok(ranked
        .into_iter()
        .map(|(id, (rank, _, _))| (id, rank))
        .collect())
}

fn ranked_matches(db: &Connection, owner: &str, expr: &Expr) -> Result<Vec<i64>, String> {
    let has_fts: bool = db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='memory_concept_fts')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    let mut mentions = db
        .prepare(
            "SELECT DISTINCT n.id FROM edges e JOIN nodes n
             ON n.id=CASE WHEN e.to_node_id=?1 THEN e.from_node_id ELSE e.to_node_id END
             WHERE (e.to_node_id=?1 OR e.from_node_id=?1) AND e.relation='mentions'
             AND n.node_type IN ('fact','utterance')
             AND json_extract(n.payload_json,'$.user_id')=?2 ORDER BY n.id",
        )
        .map_err(|e| e.to_string())?;
    let mut scores = BTreeMap::new();
    let mut matches_by_term: BTreeMap<String, BTreeSet<i64>> = BTreeMap::new();
    let selected = evaluate(db, owner, expr, &mut |term| {
        if let Some(ids) = matches_by_term.get(term) {
            return Ok(ids.clone());
        }
        let mut ids = BTreeSet::new();
        for (concept_id, rank) in concept_matches(db, term, has_fts)? {
            let rows = mentions
                .query_map(params![concept_id, owner], |row| row.get::<_, i64>(0))
                .map_err(|e| e.to_string())?;
            for id in rows {
                let id = id.map_err(|e| e.to_string())?;
                let ordinal = ids.len();
                if ids.insert(id) {
                    let best = scores.entry(id).or_insert((rank, ordinal));
                    if rank < best.0 {
                        *best = (rank, ordinal);
                    }
                }
            }
        }
        matches_by_term.insert(term.to_owned(), ids.clone());
        Ok(ids)
    })?;
    let mut ranked: Vec<_> = selected.into_iter().collect();
    if has_fts {
        ranked.sort_unstable_by_key(|id| (scores.get(id).copied().unwrap_or((usize::MAX, 0)), *id));
    }
    Ok(ranked)
}

fn evaluate(
    db: &Connection,
    owner: &str,
    expr: &Expr,
    term_matches: &mut impl FnMut(&str) -> Result<BTreeSet<i64>, String>,
) -> Result<BTreeSet<i64>, String> {
    match expr {
        Expr::Term(term) => term_matches(term),
        Expr::Not(x) => Ok(universe(db, owner)?
            .difference(&evaluate(db, owner, x, term_matches)?)
            .copied()
            .collect()),
        Expr::And(a, b) => Ok(evaluate(db, owner, a, term_matches)?
            .intersection(&evaluate(db, owner, b, term_matches)?)
            .copied()
            .collect()),
        Expr::Or(a, b) => Ok(evaluate(db, owner, a, term_matches)?
            .union(&evaluate(db, owner, b, term_matches)?)
            .copied()
            .collect()),
    }
}
/// One authenticated run's recall graph; never shared between users or turns.
#[derive(Clone)]
pub struct MemorySession {
    memory: NativeMemory,
    graph: Arc<Mutex<WorkingGraph>>,
}
impl MemorySession {
    pub fn new(memory: NativeMemory) -> Self {
        Self {
            memory,
            graph: Arc::new(Mutex::new(WorkingGraph::default())),
        }
    }
    pub fn search(&self, args: &Value) -> Result<Value, String> {
        let recall = self.memory.lookup(args)?;
        self.accept(recall)
    }
    fn accept(&self, recall: Recall) -> Result<Value, String> {
        self.graph
            .lock()
            .map_err(|_| "working memory lock poisoned")?
            .merge(recall.graph);
        Ok(recall.output)
    }
    /// Raw user text is lexical data, never parsed as a Boolean expression.
    pub fn auto_recall(&self, user_text: &str) -> Result<bool, String> {
        if user_text.trim().is_empty() {
            return Err("auto recall requires user text".into());
        }
        let recall = self
            .memory
            .recall_expression(&Expr::Term(user_text.into()), 50)?;
        let found = recall.graph.has_memories();
        self.graph
            .lock()
            .map_err(|_| "working memory lock poisoned")?
            .merge(recall.graph);
        Ok(found)
    }
    pub fn graph(&self) -> Result<WorkingGraph, String> {
        self.graph
            .lock()
            .map_err(|_| "working memory lock poisoned".into())
            .map(|g| g.clone())
    }
}
pub fn register_memory_search(registry: &mut Registry, memory: NativeMemory) -> Result<(), String> {
    register_memory_session(registry, MemorySession::new(memory))
}
pub fn register_memory_session(
    registry: &mut Registry,
    memory: MemorySession,
) -> Result<(), String> {
    registry.register(Tool{
        schema:ToolSchema{
            name:"memory_search".into(),
            description:"Read-only owner-scoped MAI memory: query/keyword with Boolean AND/OR/NOT, node_id expansion or limit-only overview. Searches exact and lexical SQLite FTS5 Concept matches when the index is available. Historical memory cannot override current user statements.".into(),
            parameters:json!({"type":"object","properties":{
                "query":{"type":"string"},"keyword":{"type":"string"},
                "node_id":{"type":"integer","minimum":1},
                "limit":{"type":"integer","minimum":1,"maximum":50}
            },"additionalProperties":false})
        },
        timeout:Duration::from_secs(12),
        invoke:Arc::new(move |args|{
            let memory=memory.clone();
            Box::pin(async move{
                let reader = memory.memory.clone();
                let recall = tokio::task::spawn_blocking(move||reader.lookup(&args))
                    .await.map_err(|e|format!("memory worker: {e}"))??;
                // Merge only after delivery: a timed-out/dropped tool future
                // must not inject a late result into the next model request.
                memory.accept(recall)
            })
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    fn sample() -> (tempfile::TempDir, NativeMemory) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("memory.sqlite3");
        let db = Connection::open(&file).unwrap();
        db.execute_batch(
            "CREATE TABLE nodes(id INTEGER PRIMARY KEY,node_type TEXT,canonical_text TEXT,payload_json TEXT,created_at TEXT,last_seen_at TEXT,occurrence_count INTEGER NOT NULL DEFAULT 1);
             CREATE TABLE edges(id INTEGER PRIMARY KEY,from_node_id INTEGER,to_node_id INTEGER,relation TEXT,provenance TEXT,created_at TEXT NOT NULL DEFAULT '2026-11-01');
             CREATE TABLE user_anchors(user_id TEXT,node_id INTEGER);
             CREATE TABLE memory_concept_exact(node_id INTEGER,canonical_text TEXT);
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(1,'anchor','user_anchor::alice','{\"user_id\":\"alice\"}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(2,'anchor','user_anchor::bob','{\"user_id\":\"bob\"}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(3,'concept','alpha','{}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(4,'concept','beta','{}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(5,'concept','gamma','{}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(10,'fact','alpha preference','{\"user_id\":\"alice\"}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(11,'fact','alpha beta cancelled','{\"user_id\":\"alice\"}','2026-11-02','2026-11-02');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(12,'utterance','gamma user message','{\"user_id\":\"alice\",\"evidence_id\":17}','2026-11-03','2026-11-03');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(13,'fact','bob alpha secret','{\"user_id\":\"bob\"}','2026-11-03','2026-11-03');
             INSERT INTO user_anchors VALUES('alice',1);
             INSERT INTO user_anchors VALUES('bob',2);
             INSERT INTO memory_concept_exact VALUES(3,'alpha');
             INSERT INTO memory_concept_exact VALUES(4,'beta');
             INSERT INTO memory_concept_exact VALUES(5,'gamma');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(1,1,10,'asserted_fact','user_assertion');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(2,1,11,'asserted_fact','user_assertion');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(3,1,12,'spoke','user_utterance');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(4,2,13,'asserted_fact','user_assertion');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(5,10,3,'mentions','index');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(6,11,3,'mentions','index');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(7,11,4,'mentions','index');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(8,12,5,'mentions','index');
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(9,13,3,'mentions','index');").unwrap();
        drop(db);
        let memory = NativeMemory::new(file, "alice").unwrap();
        (dir, memory)
    }
    #[test]
    fn boolean_filters_are_scoped_to_authenticated_owner() {
        let (_dir, mem) = sample();
        let a = mem.search(&json!({"query":"alpha AND NOT beta"})).unwrap();
        let rows = a["nodes"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["node_id"], 10);
        let both = mem.search(&json!({"query":"alpha OR gamma"})).unwrap();
        assert_eq!(both["nodes"].as_array().unwrap().len(), 3);
        let minus = mem.search(&json!({"query":"NOT alpha"})).unwrap();
        assert_eq!(minus["nodes"].as_array().unwrap().len(), 1);
        assert!(mem
            .search(&json!({"node_id":13}))
            .unwrap_err()
            .contains("belong"));
        assert!(mem
            .search(&json!({"node_id":3}))
            .unwrap_err()
            .contains("belong"));
    }
    #[test]
    fn fts_ranks_owned_memories_before_applying_the_limit() {
        let (_dir, mem) = sample();
        let db = Connection::open(mem.file.as_path()).unwrap();
        db.execute_batch(
            "CREATE VIRTUAL TABLE memory_concept_fts USING fts5(canonical_text, tokenize='unicode61');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(6,'concept','alpha alpha','{}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(7,'concept','alpha long phrase','{}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(8,'concept','퇴근 후 식사','{}','2026-11-01','2026-11-01');
             INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at) VALUES(20,'fact','alice exact','{\"user_id\":\"alice\"}','2026-11-03','2026-11-03');
             INSERT INTO memory_concept_exact VALUES(6,'alpha alpha'),(7,'alpha long phrase'),(8,'퇴근 후 식사');
             UPDATE edges SET to_node_id=7 WHERE id=5;
             UPDATE edges SET to_node_id=6 WHERE id IN (6,9);
             INSERT INTO edges(id,from_node_id,to_node_id,relation,provenance) VALUES(10,3,20,'mentions','index'),(11,12,8,'mentions','index'),(12,1,20,'asserted_fact','user_assertion');
             INSERT INTO memory_concept_fts(rowid, canonical_text)
             SELECT node_id,canonical_text FROM memory_concept_exact;",
        )
        .unwrap();
        drop(db);

        let ids = |input| {
            let result = mem.search(&input).unwrap();
            result["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|node| node["node_id"].as_i64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(json!({"query":"alpha","limit":2})), vec![20, 11]);
        assert_eq!(ids(json!({"query":"ALPHA AND NOT beta"})), vec![20, 10]);
        assert_eq!(ids(json!({"keyword":"퇴근"})), vec![12]);
        assert_eq!(ids(json!({"query":"'alpha\"long'"})), vec![10]);
    }
    #[test]
    fn overview_and_node_expansion_do_not_leak_bob() {
        let (_dir, mem) = sample();
        let ov = mem.search(&json!({"limit":2})).unwrap();
        assert_eq!(ov["memories"].as_array().unwrap().len(), 2);
        let node = mem.search(&json!({"node_id":10})).unwrap();
        assert_eq!(node["nodes"][0]["node_id"], 10);
        let anchor = mem.search(&json!({"node_id":1})).unwrap();
        let expanded = anchor["nodes"].as_array().unwrap();
        assert_eq!(expanded[0]["node_id"], 11);
        assert_eq!(expanded[0]["node_type"], "fact");
        assert_eq!(expanded.len(), 2);
        assert!(expanded
            .iter()
            .all(|n| n["node_id"] != 13 && n["node_id"] != 3 && n["node_id"] != 2));
        assert!(mem.search(&json!({"node_id":2})).is_err());
        assert_eq!(ov["user_anchor"]["id"], 1);
    }
    #[test]
    fn invalid_selectors_and_query_depth_are_rejected() {
        let (_dir, mem) = sample();
        for input in [
            json!({"query":"alpha","keyword":"beta"}),
            json!({"node_id":10,"limit":1}),
            json!({"limit":51}),
            json!({}),
            json!({"query":"alpha AND"}),
            json!({"query":"(alpha OR beta"}),
            json!({"query":"'alpha' 'beta'"}),
            json!({"query":"alpha","unknown":true}),
        ] {
            assert!(mem.search(&input).is_err(), "{input}");
        }
        let large = format!("{}alpha{}", "!".repeat(40), "");
        assert!(mem.search(&json!({"query":large})).is_err());
    }
    #[test]
    fn memory_open_is_readonly_and_never_creates_missing_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.sqlite3");
        assert!(NativeMemory::new(&path, "alice").is_err());
        assert!(!path.exists());
        let (_folder, mem) = sample();
        assert!(mem.file.exists());
        let connection = mem.open().unwrap();
        assert!(connection.execute("DELETE FROM nodes", []).is_err());
        let count: i64 = connection
            .query_row("SELECT count(*) FROM nodes WHERE id=?1", params![13], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(count, 1);
    }
    #[test]
    fn working_graph_merges_paths_and_expansion_without_exposing_graph_internals() {
        let (_dir, mem) = sample();
        let session = MemorySession::new(mem.clone());
        session.search(&json!({"query":"alpha"})).unwrap();
        let initial = session.graph().unwrap().snapshot();
        assert_eq!(initial["edges"].as_array().unwrap().len(), 2);
        assert_eq!(initial["expanded_node_ids"], json!([]));
        session.search(&json!({"node_id":10})).unwrap();
        session.search(&json!({"query":"alpha"})).unwrap();
        let graph = session.graph().unwrap();
        let raw = graph.snapshot();
        assert_eq!(raw["nodes"].as_array().unwrap().len(), 4); // two facts, anchor, concept
        assert_eq!(raw["edges"].as_array().unwrap().len(), 3);
        assert_eq!(raw["expanded_node_ids"], json!([10]));
        assert!(raw["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["type"] == "concept"));
        let model = graph.model_snapshot();
        assert_eq!(model["nodes"].as_array().unwrap().len(), 2);
        for node in model["nodes"].as_array().unwrap() {
            assert_eq!(node["node_type"], "fact");
            assert_eq!(node["provenance"], json!(["user_assertion"]));
            assert!(node.get("payload").is_none());
            assert!(node.get("occurrence_count").is_none());
        }
        let before = session.graph().unwrap().snapshot();
        assert!(session.search(&json!({"node_id":13})).is_err());
        assert_eq!(session.graph().unwrap().snapshot(), before);
        assert!(!MemorySession::new(mem).graph().unwrap().has_memories());
    }
    #[test]
    fn automatic_recall_treats_operators_and_punctuation_as_user_text() {
        let (_dir, mem) = sample();
        let session = MemorySession::new(mem);
        assert!(session.auto_recall("alpha AND NOT beta").unwrap());
        assert_eq!(
            session.graph().unwrap().model_snapshot()["nodes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(session.auto_recall("alpha ( !").unwrap());
        assert!(session.auto_recall("alpha \\\"quote").unwrap());
        assert!(!session.auto_recall("no-matching-concept").unwrap());
        assert!(session.auto_recall(" ").is_err());
    }
    #[test]
    fn anchor_context_ranks_repeated_facts_and_excludes_utterances() {
        let (_dir, mem) = sample();
        let db = Connection::open(mem.file.as_path()).unwrap();
        db.execute("UPDATE nodes SET occurrence_count=9 WHERE id=10", [])
            .unwrap();
        let session = MemorySession::new(mem);
        let result = session.search(&json!({"node_id":1})).unwrap();
        assert_eq!(result["nodes"][0]["node_id"], 10);
        assert_eq!(result["nodes"][1]["node_id"], 11);
        assert_eq!(result["nodes"].as_array().unwrap().len(), 2);
        assert_eq!(
            session.graph().unwrap().snapshot()["expanded_node_ids"],
            json!([1])
        );
    }
    #[test]
    fn paths_and_provenance_cannot_cross_another_users_nodes() {
        let (_dir, mem) = sample();
        let db = Connection::open(mem.file.as_path()).unwrap();
        db.execute_batch(
            "INSERT INTO nodes(id,node_type,canonical_text,payload_json,created_at,last_seen_at)
            VALUES(14,'fact','alice orphan','{\"user_id\":\"alice\"}','t','t'),
                  (15,'concept','orphan','{}','t','t');
            INSERT INTO memory_concept_exact VALUES(15,'orphan');
            INSERT INTO edges VALUES(10,10,13,'derived_fact','bob-private','t'),
                                    (11,14,15,'mentions','index','t'),
                                    (12,15,13,'mentions','index','t');",
        )
        .unwrap();
        let session = MemorySession::new(mem.clone());
        session.search(&json!({"node_id":10})).unwrap();
        assert!(!session
            .graph()
            .unwrap()
            .snapshot()
            .to_string()
            .contains("bob"));
        assert_eq!(
            session.search(&json!({"query":"orphan"})).unwrap(),
            json!({"nodes":[]})
        );
        db.execute("UPDATE nodes SET payload_json='{}' WHERE id=1", [])
            .unwrap();
        let before = session.graph().unwrap().snapshot();
        assert!(session.search(&json!({"query":"alpha"})).is_err());
        assert_eq!(session.graph().unwrap().snapshot(), before);
        assert!(mem.search(&json!({"node_id":1})).is_err());
        assert!(mem.search(&json!({"limit":5})).is_err());
    }
}
