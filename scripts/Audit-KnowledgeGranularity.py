"""Read-only granularity audit. Never exports knowledge bodies or changes classifications."""
import argparse
import collections
import datetime
import hashlib
import itertools
import json
import pathlib
import re
import statistics
import subprocess
import uuid

ROOT = pathlib.Path(__file__).resolve().parents[1]
DEST = ROOT / '.runtime' / 'knowledge-granularity-audits' / datetime.datetime.now(datetime.timezone.utc).strftime('%Y%m%dT%H%M%S%fZ')


def query(sql):
    result = subprocess.run(
        ['docker', 'compose', 'exec', '-T', 'postgres', 'psql', '-X', '-qAt',
         '-v', 'ON_ERROR_STOP=1', '-U', 'echelon', '-d', 'echelon'],
        cwd=ROOT, input=sql.encode('utf-8'), stdout=subprocess.PIPE,
        stderr=subprocess.PIPE, check=True,
    )
    return [json.loads(line) for line in result.stdout.decode('utf-8').splitlines() if line]


def snapshot(tenant):
    return query(f"""BEGIN TRANSACTION READ ONLY;
SELECT jsonb_build_object('items',count(*),'fingerprint',md5(string_agg(md5(to_jsonb(i)::text),'' ORDER BY id))) FROM knowledge_items i WHERE tenant_id='{tenant}';
SELECT jsonb_build_object('revisions',count(*),'fingerprint',md5(string_agg(md5(to_jsonb(r)::text),'' ORDER BY tenant_id,item_id,version))) FROM knowledge_revisions r WHERE tenant_id='{tenant}';
COMMIT;""")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--tenant-id', type=uuid.UUID)
    args = parser.parse_args()
    tenants = query('SELECT jsonb_build_object(\'id\',id) FROM tenants;')
    if args.tenant_id is None and len(tenants) != 1:
        parser.error('Specify --tenant-id when multiple tenants exist')
    tenant = str(args.tenant_id) if args.tenant_id else tenants[0]['id']
    if tenant not in {t['id'] for t in tenants}:
        parser.error('Unknown tenant')
    before = snapshot(tenant)
    rows = query(f"""BEGIN TRANSACTION READ ONLY;
SELECT jsonb_build_object('id',i.id,'version',i.version,'scope',i.retention_scope,'document',r.document)
FROM knowledge_items i JOIN knowledge_revisions r ON r.tenant_id=i.tenant_id AND r.item_id=i.id AND r.version=i.version WHERE i.tenant_id='{tenant}' ORDER BY i.id;
COMMIT;""")
    sizes = query(f"SELECT jsonb_build_object('id',id,'bytes',octet_length(body)) FROM artifacts WHERE tenant_id='{tenant}';")
    sizes = {r['id']: r['bytes'] for r in sizes}
    central = [r for r in rows if r['scope'] == 'central']
    categories = collections.Counter(r['document']['category'] for r in central)
    review = []
    exact = collections.defaultdict(list)
    source_sizes = []
    message_spans = []
    for row in central:
        doc = row['document']
        content = doc.get('content', '')
        if content:
            exact[hashlib.sha256(content.encode()).hexdigest()].append(row['id'])
        flags = []
        for source in doc.get('sources', []):
            match = re.match(r'artifact://([0-9a-f-]{36})(?:/|$)', source.get('uri', ''))
            if match:
                source_sizes.append(sizes.get(match.group(1), 0))
            span = re.search(r'messages\s+(\d+)-(\d+)', source.get('locator', ''))
            if span:
                width = int(span[2]) - int(span[1]) + 1
                message_spans.append(width)
                if width > 1:
                    flags.append('source_locator_is_message_range')
            if not source.get('locator'):
                flags.append('source_locator_missing')
        if not doc.get('reuse'):
            flags.append('reuse_decision_missing')
        # This only identifies candidates for human/Master review, never an adoption rule.
        if '\n\n' in content:
            flags.append('multiple_paragraphs_review_cohesion')
        if flags:
            review.append({'id': row['id'], 'version': row['version'], 'title': doc['title'],
                           'flags': sorted(set(flags)), 'content_chars': len(content)})
    shingles = []
    for row in central:
        normalized = re.sub(r'\s+', '', row['document'].get('content', '').lower())
        shingles.append({normalized[i:i+5] for i in range(max(0, len(normalized)-4))})
    similarities = []
    for i, j in itertools.combinations(range(len(central)), 2):
        a, b = shingles[i], shingles[j]
        if not a or not b or min(len(a), len(b)) / max(len(a), len(b)) < .6:
            continue
        shared = len(a & b)
        score = shared / (len(a) + len(b) - shared)
        if score >= .6:
            similarities.append({'left': central[i]['id'], 'right': central[j]['id'],
                                 'left_title': central[i]['document']['title'],
                                 'right_title': central[j]['document']['title'],
                                 'score': round(score, 4), 'semantic_duplicate_confirmed': False})
    after = snapshot(tenant)
    if before != after:
        raise RuntimeError('Knowledge changed concurrently; repeat audit on a stable snapshot')
    lengths = [len(r['document'].get('content', '')) for r in central]
    report = {
        'audited_at_utc': datetime.datetime.now(datetime.timezone.utc).isoformat(),
        'read_only': True, 'knowledge_unchanged': before == after, 'snapshot': before,
        'tenant_id': tenant,
        'central_count': len(central), 'task_local_count': len(rows)-len(central),
        'categories': dict(categories), 'max_content_chars': max(lengths, default=0),
        'median_content_chars': statistics.median(lengths) if lengths else 0,
        'missing_reuse': sum(not r['document'].get('reuse') for r in central),
        'without_knowledge_relations': sum(not r['document'].get('relations') for r in central),
        'all_sources_artifact_only': sum(bool(r['document'].get('sources')) and all(
            s.get('uri', '').startswith('artifact://') for s in r['document']['sources']) for r in central),
        'max_source_artifact_bytes': max(source_sizes, default=0),
        'max_source_message_span': max(message_spans, default=0),
        'range_locator_items': sum('source_locator_is_message_range' in r['flags'] for r in review),
        'exact_content_duplicate_groups': [v for v in exact.values() if len(v)>1],
        'similarity_method': 'normalized character 5-gram Jaccard; >=0.6 is a review candidate only',
        'similarity_candidates': sorted(similarities, key=lambda p: -p['score']),
        'review_candidates': review,
        'limitations': ['No automatic splitting, reclassification or truth changes.',
                        'Multiple steps/paragraphs can form one reusable procedure.',
                        'A conversation citation is provenance, not independent verification of its claims.',
                        'Similarity is structural, not a semantic duplicate verdict.'],
    }
    DEST.mkdir(parents=True, exist_ok=True)
    (DEST / 'audit.json').write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding='utf-8')
    print(json.dumps({k: v for k, v in report.items() if k not in (
        'review_candidates', 'similarity_candidates', 'snapshot', 'exact_content_duplicate_groups')}, ensure_ascii=False))
    print(json.dumps({'similarity_candidate_pairs': len(similarities),
                      'exact_duplicate_groups': len(report['exact_content_duplicate_groups'])}))


if __name__ == '__main__':
    main()
