# Agent memory

Long-term memory for AI agents, built into the database: an agent stores facts ("Alice is vegetarian", "deploys go
through staging first"), finds them again in later sessions, and corrects or forgets them when they change. It does
what mem0 and Supermemory do, on Chronos's own vector and text search, and every memory is versioned like any other
row.

The database makes no LLM or embedding calls:

- **Your agent's LLM** decides what is worth remembering, whether a new fact replaces an old one, and ranks what it
  reads back.
- **Your app** embeds memory text with the embedding model it already uses and sends the vectors. Without vectors,
  memories are still stored and found by their words.
- **Chronos** stores memories, keeps scopes apart, versions every change, and returns scored candidates with the
  reasons for each score.

## What only Chronos does

- **History per memory.** `memory_history` lists every version: when, in which world, by which agent, and what
  changed (added, updated, forgotten, restored, deleted).
- **Recall as of a time.** `as_of` searches memory as it was: what did the agent know before Tuesday's bad session?
- **Undo.** A forgotten memory is restored with `memory_update` and `restore: true`; a bad batch is undone with
  `restore` or `undo_merge` on its world.
- **Memories behind review.** An agent writes memories in its own world. Merge rules (or a person) decide what reaches
  shared memory in `main`, exactly as for its other changes.
- **Just a table.** Memories are rows of `agent_memory`: query them with SQL, join them with your data, diff them,
  back them up.

## Tools and endpoints

The same operations are MCP tools (`memory_add`, ...), HTTP endpoints (`POST /v1/memory_add`, ...) and, for search,
a SQL function. Each takes `branch` (default `main`) and `table` (default `agent_memory`).

Every call names a **scope**: at least one of `user_id`, `agent_id`, `session_id`, `app_id` (at the top level or in
`scope`). A search sees only the memories whose scope matches every key it gives.

| Operation | Arguments | Answer |
|---|---|---|
| `memory_add` | `content` (one self-contained sentence), scope, `vector`, `kind`, `source`, `tags`, `entities`, `importance` (0 to 1, default 0.5), `dry_run`, `on_conflict` (`add` or `skip`) | `id`, `written`, `near` (similar memories of the scope), `suggestion`: `add`, `update:<id>` or `duplicate:<id>` |
| `memory_search` | scope, `query` and/or `vector`, `k` (10), `tags` (all required), `entities` (lift), `kind`, `since_ms`, `until_ms`, `min_importance`, `include_forgotten`, `as_of`, weights | `memories`, best first, each with `score` and `signals` |
| `memory_update` | `id`, any of `content`, `vector`, `tags`, `entities`, `importance`, `kind`, `source`, `restore` | `vector_dropped`: new content without a new vector drops the old one |
| `memory_forget` | `id`, `reason`, `hard` | hidden from search and profiles, kept in history; `hard` deletes the row |
| `memory_get` | `id`, `as_of`, `with_vector` | the memory, or null |
| `memory_profile` | scope, `limit` (50), `kind`, `as_of` | the scope's active memories, most important first: load at the start of a session |
| `memory_history` | `id`, `limit` (50) | `versions`, newest first |

`as_of` is a time (`2026-11-20 10:00`, UTC unless it says), a time ago (`-2 days`) or ms since 1970. History and
`as_of` reach back as far as the database keeps history (its retention); an in-memory database keeps none.

### Deduplication, decided by your LLM

`memory_add` first searches the scope for the new memory's words and vector. It suggests `duplicate:<id>` when an
existing memory has the same words, and `update:<id>` when one is close (cosine similarity of 0.92 or more, or 80% of
the words shared). Nothing is decided for you: with `dry_run` nothing is written, so your LLM reads `near` and calls
`memory_update` on the old memory or `memory_add` again. `on_conflict: skip` writes only when the suggestion is `add`.

### Scores

Text candidates come from the table's BM25 index (with typo tolerance), vector candidates from its vector index, each
over-fetched and filtered by scope in the index. One score per memory:

```
1/(60 + text rank) + 1/(60 + vector rank)          reciprocal rank fusion, as find fuses
+ w_recency * 2^(-age / half_life_days)            w_recency 0.005, half_life_days 30
+ w_importance * importance                        w_importance 0.005
+ w_entity * entities named in the search          w_entity 0.003
```

Each memory comes back with `signals`: `text_rank`, `vector_rank`, `similarity` (cosine), `recency`, `importance`,
`entities_matched`. Rank the top few again with your LLM for the question at hand.

### Vectors

Use one embedding model per table: every vector must have the same length (others are left out of vector search).
Vectors are stored normalized, so similarity is cosine. Without vectors, "likes pasta" does not find "enjoys Italian
food": send vectors for recall by meaning.

## Example (MCP)

```json
{"name": "memory_add", "arguments": {"user_id": "alice", "content": "Alice is vegetarian",
  "kind": "preference", "tags": ["food"], "vector": [0.012, -0.044, ...]}}
{"name": "memory_search", "arguments": {"user_id": "alice", "query": "what can I cook for Alice?",
  "vector": [0.009, -0.051, ...], "k": 5}}
```

## SQL

```sql
select id, score, content
from memory_search('what can I cook for Alice?', '{"user_id": "alice"}', 5, '{"vector": [0.009, -0.051]}');

select * from agent_memory where scope->>'user_id' = 'alice';   -- the rows themselves
```

`memory_search(query, scope [, k [, options]])` runs on the statement's world, so `AS OF` and a transaction's own
writes count; `options` takes the search's other arguments. Write memories through the tools or the API, so they get
ids, timestamps and normalized vectors.

## Memory behind review

1. The agent forks its own world (`fork`) and passes it as `branch` to the memory tools.
2. A merge policy for the agent decides what reaches `main`, for example `tables = [agent_memory]` and
   `review_columns = [agent_memory.content]` to have a person approve each shared fact. Forgetting is an update, so
   `max_deletes = 0` still lets it through.
3. A bad merge is undone with `undo_merge`; `memory_history` shows which world each version came from.
