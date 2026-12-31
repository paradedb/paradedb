<h1 align="center">
  <a href="https://paradedb.com">
    <picture align=center>
      <source media="(prefers-color-scheme: dark)" srcset="docs/logo/paradedb-logo-dark-large.svg">
      <source media="(prefers-color-scheme: light)" srcset="docs/logo/paradedb-logo-light-large.svg">
      <img alt="The ParadeDB logo." src="docs/logo/paradedb-logo-light-large.svg">
    </picture>
  </a>
  <br>
</h1>

<p align="center">
  <b>Just use Postgres</b><br/>
  One Postgres for your application data, full-text search, vector retrieval, and aggregations.
</p>

<h3 align="center">
  <a href="https://paradedb.com">Website</a> &bull;
  <a href="https://www.paradedb.com/docs/start/introduction">Docs</a> &bull;
  <a href="https://paradedb.com/slack">Community</a> &bull;
  <a href="https://paradedb.com/blog/">Blog</a> &bull;
  <a href="https://www.paradedb.com/docs/project/changelog">Changelog</a>
</h3>

<p align="center">
  <a href="https://hub.docker.com/r/paradedb/paradedb"><img src="https://img.shields.io/docker/pulls/paradedb/paradedb" alt="Docker Pulls"></a>&nbsp;
  <a href="https://github.com/paradedb/paradedb?tab=AGPL-3.0-1-ov-file#readme"><img src="https://img.shields.io/github/license/paradedb/paradedb?color=blue" alt="License"></a>&nbsp;
  <a href="https://paradedb.com/slack"><img src="https://img.shields.io/badge/Community-Join%20Slack-purple?logo=slack" alt="Community"></a>&nbsp;
  <a href="https://x.com/paradedb"><img src="https://img.shields.io/twitter/follow/paradedb" alt="Follow @paradedb"></a>
</p>

---

## Installation

To run ParadeDB locally with Docker and open a `psql` session:

```bash
curl -fsSL https://paradedb.com/install.sh | sh
```

When you're ready to deploy, get started on [ParadeDB Cloud](https://www.paradedb.com/docs/operate/deploy/cloud) for a fully managed experience, or explore our [self-hosted deployment options](https://www.paradedb.com/docs/operate/deploy/overview).

## What is ParadeDB?

[ParadeDB](https://paradedb.com) upgrades Postgres with a custom index for fast full-text and vector search, BM25 scoring, filters, facets, aggregations, and joins. Built as a Postgres extension, it keeps your application data and search engine in one database with standard SQL and ACID transactions.

- [x] [Full-Text Search](https://www.paradedb.com/docs/concepts/full-text/overview)
  - [x] [BM25 Scoring](https://www.paradedb.com/docs/reference/full-text/score)
  - [x] [Top K](https://www.paradedb.com/docs/reference/filtering-and-sorting/top-k)
  - [x] [Highlighting](https://www.paradedb.com/docs/reference/full-text/highlight)
  - [x] [Tokenizers & Token Filters](https://www.paradedb.com/docs/reference/tokenizers/overview)
- [x] [Vector Search](https://www.paradedb.com/docs/concepts/vector/overview)
  - [x] [Filtered Vector Search](https://www.paradedb.com/docs/reference/vector/querying#filtered-nearest-neighbors)
  - [x] [Distance Metrics](https://www.paradedb.com/docs/reference/vector/querying#distance-operators)
  - [x] [Recall Tuning](https://www.paradedb.com/docs/reference/vector/tuning)
  - [x] [Quantization](https://www.paradedb.com/docs/reference/indexing/field-types/vector#param-quantization)
  - [x] [pgvector Compatibility](https://www.paradedb.com/docs/reference/indexing/field-types/vector#compatibility-with-pgvector-types)
- [x] [Hybrid Search](https://www.paradedb.com/docs/reference/hybrid/overview)
- [x] [Filtering](https://www.paradedb.com/docs/reference/filtering-and-sorting/filtering/overview)
- [x] [Aggregates](https://www.paradedb.com/docs/reference/aggregates/overview)
  - [x] [Columnar Storage](https://www.paradedb.com/docs/reference/indexing/columnar)
  - [x] [Bucket & Metrics](https://www.paradedb.com/docs/reference/aggregates/overview)
  - [x] [Facets](https://www.paradedb.com/docs/reference/aggregates/facets)
- [x] [JOINs](https://www.paradedb.com/docs/reference/joins/overview)

Star and watch this repository to follow along. See our [current projects](https://github.com/paradedb/paradedb/projects?query=is%3Aopen) and [long-term roadmap](https://www.paradedb.com/docs/project/roadmap).

## How It Works

ParadeDB integrates battle-tested Rust libraries for search and analytics inside Postgres, contributing upstream whenever possible. Our primary dependencies are:

- [pgrx](https://github.com/pgcentralfoundation/pgrx) — bridges Postgres and Rust
- [Tantivy](https://github.com/quickwit-oss/tantivy) — powers full-text and vector search
- [Apache DataFusion](https://github.com/apache/datafusion) — handles OLAP processing

For a deeper dive, see our [architecture docs](https://www.paradedb.com/docs/concepts/architecture) or [CMU Database Group talk](https://db.cs.cmu.edu/events/building-blocks-paradedb-philippe-noel/).

## Experimental S3 segment storage

You can store a ParadeDB index's finished segments in S3. A segment is a batch of searchable data. Your table stays in Postgres, and your application keeps using the same SQL.

### Enable S3 on an index

A database administrator defines a named destination in `postgresql.conf`. The profile tells ParadeDB where to store files. The Postgres server gets AWS credentials separately through the AWS SDK.

```ini
paradedb.s3_profiles = '{"archive":{"bucket":"example-search","region":"us-east-1","prefix":"prod/catalog"}}'
```

[Configure the bucket and server](docs/operate/index-maintenance/s3-segments.mdx) first. A superuser can then choose the profile when creating an index or adding S3 to an existing one. Run **one** of these commands.

```sql
CREATE INDEX products_search ON products
USING paradedb (id, description, (category::pdb.literal))
WITH (s3_profile = 'archive');
```

```sql
ALTER INDEX products_search SET (s3_profile = 'archive');
```

### Which queries work?

**S3 supports permanent, logged ParadeDB indexes for text, vectors, or both.** Existing searches on eligible indexes use the same operators and functions. For example, this query ranks matching products and filters by category.

```sql
SELECT id, pdb.score(id)
FROM products
WHERE description ||| 'wireless' AND category = 'Audio'
ORDER BY pdb.score(id) DESC, id
LIMIT 10;
```

For a table with a pgvector `embedding` column, the same setting works for a combined text and vector index.

```sql
CREATE INDEX products_hybrid ON products
USING paradedb (id, description, (category::pdb.literal), embedding vector_cosine_ops)
WITH (s3_profile = 'archive');
```

We've checked representative text searches, exact filters, BM25 ranking, highlighting, grouped counts, joins, parallel scans, nearest neighbors, filtered vector search and hybrid ranking. We haven't verified every query or plan.

Postgres uses the same row estimates and rules for choosing joins and parallel workers regardless of where the index files live. **Even plain `EXPLAIN` can read from S3** if the planner needs index data that isn't cached. The first plan can take longer and incur S3 request charges.

For single-table queries on local or S3 indexes, run `SUM(bigint)` and `pdb.agg` separately if your terms aggregation uses a numeric JSON field, a numeric `missing` value for a text array, or the same array twice in nested terms. ParadeDB rejects these combinations to keep sums exact and groups distinct.

When a join groups a text array, `pdb.agg` puts a numeric `missing` value of `7` in the same bucket as the text `"7"`. Choose a placeholder that doesn't appear in your data if you need a separate bucket for missing values.

### What changes under the hood?

- **Writes** flush on the usual schedule. Postgres keeps finished segments smaller than 100 KiB locally. It uploads larger segments directly from temporary files and records the verified version in WAL. Set `s3_min_segment_size` on the index to change the cutoff. Zero uploads every finished segment.
- **Vector builds** group similar vectors using temporary files on the server. Only the finished files go to S3. Vector search uses the same distance operators, clustering and quantization settings as local indexes.
- **Existing indexes** move eligible segments to S3 in the background, largest first. Searches can read local and remote segments together.
- **Reads** fetch the parts of each file the query needs. An optional shared disk cache lets later queries reuse those bytes. A query fails if required data is missing from the cache and S3 is unavailable.
- **Deletes** take effect through Postgres. VACUUM writes a separate delete mask wherever the segment lives.

Use `EXPLAIN ANALYZE` to see S3 reads and cache hits. Check `S3 Planning` for work done before execution, `S3` on each base scan and `S3 Execution` for other reads. A superuser can run `SELECT * FROM pdb.s3_storage('archive');` to inspect storage usage.

To move back to local storage, run `ALTER INDEX products_search RESET (s3_profile);` followed by `REINDEX INDEX products_search;`. **Keep all completed S3 object versions**, even after a rebuild or drop. Backups and older snapshots can still need them.

## Integrations

ParadeDB integrates with the tools you already use, with more on the way.

### ORMs & Frameworks

- [Prisma](https://github.com/paradedb/prisma-paradedb)
- [Drizzle](https://github.com/paradedb/drizzle-paradedb)
- [Django](https://github.com/paradedb/django-paradedb)
- [SQLAlchemy](https://github.com/paradedb/sqlalchemy-paradedb)
- [Rails](https://github.com/paradedb/rails-paradedb)
- [EF Core](https://github.com/paradedb/efcore-paradedb)
- More coming (Laravel, Diesel, and others)

### AI Agents

- [Agent Skills](https://github.com/paradedb/agent-skills)
- [MCP Integration](https://www.paradedb.com/docs/start/ai-agents)
- [Cursor Plugin](https://cursor.com/marketplace/parade-db)

### PaaS Providers

- [Railway](https://www.paradedb.com/docs/operate/deploy/cloud-platforms/railway)
- [Render](https://www.paradedb.com/docs/operate/deploy/cloud-platforms/render)
- [Fly.io](https://www.paradedb.com/docs/operate/deploy/cloud-platforms/fly)
- [Dokku](https://www.paradedb.com/docs/operate/deploy/cloud-platforms/dokku)
- [DigitalOcean](https://www.paradedb.com/docs/operate/deploy/cloud-platforms/digitalocean)

## Community & Support

- [Slack](https://paradedb.com/slack) — ask questions, share what you're building
- [GitHub Discussions](https://github.com/paradedb/paradedb/discussions) — longer-form Q&A
- [GitHub Issues](https://github.com/paradedb/paradedb/issues/new/choose) — bug reports and feature requests
- [Email](mailto:sales@paradedb.com) — enterprise support and commercial licensing

## Contributing

We welcome contributions of all sizes! Check out our [good first issues](https://github.com/paradedb/paradedb/labels/good%20first%20issue) to get started. For larger contributions, we recommend discussing them with us in [Slack](https://paradedb.com/slack) first. See our [Contributing Guide](/CONTRIBUTING.md) and [Code of Conduct](/CODE_OF_CONDUCT.md) for details.

## License

ParadeDB Community is licensed under the [GNU Affero General Public License v3.0](LICENSE).

[ParadeDB Enterprise](https://www.paradedb.com/docs/operate/deploy/enterprise) is commercially licensed and included with [ParadeDB Cloud](https://www.paradedb.com/docs/operate/deploy/cloud). To self-host ParadeDB Enterprise, [contact sales](mailto:sales@paradedb.com).
