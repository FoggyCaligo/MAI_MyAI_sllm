"""보존한 Python WorkingGraph로 Rust 비교용 입력/기대값을 재생성한다."""
import ast
import importlib.util
import json
from pathlib import Path
import sys
import types

root = Path(__file__).resolve().parents[5]
reference = root / 'python' / 'mai' / 'memory'
for name in ('reference_memory', 'reference_memory.graph'):
    package = types.ModuleType(name)
    package.__path__ = []
    sys.modules[name] = package
for name, path in (
    ('reference_memory.graph.models', reference / 'graph' / 'models.py'),
    ('reference_memory.working', reference / 'working.py'),
):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)

from reference_memory.graph.models import GraphNeighborhood, MemoryEdge, MemoryNode
from reference_memory.working import WorkingGraph


def node(ident, kind, text, payload=None, count=1):
    return MemoryNode(ident, str(ident), kind, text, payload or {}, count, '2026-11-01', '2026-11-02')


def edge(ident, source, target, relation, provenance):
    return MemoryEdge(ident, source, target, relation, provenance, '2026-11-01')

anchor = node(1, 'anchor', 'user anchor')
concept = node(2, 'concept', 'MAI', count=9)
fact = node(3, 'fact', 'project location')
utterance = node(4, 'utterance', 'original text', {'evidence_id': 8})
own = edge(10, 1, 3, 'asserted_fact', 'user_assertion')
mention = edge(11, 3, 2, 'mentions', 'fact_index')
spoke = edge(12, 1, 4, 'spoke', 'user_utterance')
derived = edge(13, 4, 3, 'derived_fact', 'user_assertion')
steps = [
    (GraphNeighborhood(3, (fact, anchor), (own,)), False),
    (GraphNeighborhood(3, (anchor, concept, fact, utterance), (own, mention, spoke, derived)), True),
    (GraphNeighborhood(4, (node(3, 'fact', 'updated metadata', count=2), utterance), (spoke,)), True),
]
graph = WorkingGraph()
cases = []
for neighborhood, mark_expanded in steps:
    delta = WorkingGraph()
    delta.merge(neighborhood, mark_expanded=mark_expanded)
    graph.merge_working(delta)
    cases.append({
        'center': neighborhood.center_node_id,
        'mark_expanded': mark_expanded,
        'nodes': [{'id': n.id, 'node_type': n.node_type, 'text': n.canonical_text,
                   'payload': n.payload, 'occurrence_count': n.occurrence_count,
                   'created_at': n.created_at} for n in neighborhood.nodes],
        'edges': [dict(id=e.id, from_node_id=e.from_node_id, to_node_id=e.to_node_id,
                       relation=e.relation, provenance=e.provenance, created_at=e.created_at)
                  for e in neighborhood.edges],
        'snapshot': graph.snapshot(),
        'model_snapshot': graph.model_snapshot(),
    })
output = Path(__file__).resolve().parent.parent / 'fixtures' / 'working-memory-parity.json'
policy = next(ast.literal_eval(statement.value)['instruction']
              for statement in ast.parse((reference / 'tools.py').read_text()).body
              if isinstance(statement, ast.Assign) and any(
                  isinstance(target, ast.Name) and target.id == '_MEMORY_MODEL_CONTEXT'
                  for target in statement.targets))
output.write_text(json.dumps({'reference': 'Python WorkingGraph at 589ed78d',
                             'temporal_precedence': policy, 'cases': cases},
                             ensure_ascii=False, indent=2) + '\n')
print(output)
