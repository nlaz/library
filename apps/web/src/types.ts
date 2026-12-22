export type SnippetWord = { t: string; m: boolean };

/** Note context on a `kind: "card"` hit. `doc`/`page` are the real
 * page the card's first mark lives on — present only on mark-cards. */
export type CardMeta = {
  id: string;
  title: string;
  doc?: string;
  page?: number;
};

export type WireHit = {
  kind: "text" | "image" | "card";
  score: number;
  doc: string;
  page: number;
  idx: number;
  img: string;
  snippet: SnippetWord[];
  boxes: [number, number, number, number][];
  crop: [number, number, number, number];
  card?: CardMeta;
};
export type WireResponse = { seq: number; phase: string; us: number; hits: WireHit[] };

export type QueryMsg = {
  seq: number;
  q: string;
  mode: "instant" | "full";
  col: string;
  kind: string;
  /** restrict to a single doc id (reader find); "" = no restriction */
  doc: string;
  /** blended-list offset for infinite-scroll continuations; omitted = 0 (first page) */
  offset?: number;
};

export type Collections = Record<string, string[]>;

export type DocState =
  | "queued"
  | "preparing"
  | "staged"
  | "text_ready"
  | "ready"
  | "failed"
  | "deleted";

/** Durable ingest status (data/status/<doc>.json), null for docs that
 * predate status tracking. */
export type DocStatus = {
  state: DocState;
  stage?: string;
  done: number;
  total: number;
  updated: number;
  error?: string;
};

export type DocInfo = {
  id: string;
  title: string | null;
  /** The file's name, without its extension — the display fallback for a
   * book nobody has titled. Null in the browser build, which has no files. */
  name?: string | null;
  pages: number;
  collections: string[];
  processing: boolean;
  status: DocStatus | null;
};

export type OcrWord = { t: string; x: number; y: number; w: number; h: number };

// --- marginalia: note-box cards ---------------------------------------------

/** Normalized [x, y, w, h], top-left origin, 0..1 — OCR word space. */
export type Box = [number, number, number, number];

export type LinkKind = "continues" | "relates";
export type CardLink = { to: string; kind: LinkKind };

/** Mirror of the Rust QuoteAnchor wire shape (serde-flattened kind tag):
 * a mark on a document page, kept as a card's evidence. */
export type QuoteAnchor = { doc: string; page: number } & (
  | { kind: "text"; w0: number; w1: number; text: string; boxes: Box[] }
  | { kind: "region"; bbox: Box }
);

export type CardRec = {
  id: string;
  title: string;
  body: string;
  evidence: QuoteAnchor[];
  links: CardLink[];
  created: number;
  modified: number;
  filed: boolean;
  split_hinted: boolean;
};

export type NewCard = {
  title: string;
  body: string;
  evidence: QuoteAnchor[];
  links: CardLink[];
};

// --- hidden perf view (Cmd+.) ---------------------------------------------

/** Constants + live corpus counts framing every perf-view screenshot. */
export type PerfMeta = {
  debug: boolean;
  emb_dim: number;
  clip_dim: number;
  k: number;
  k_doc: number;
  lex_fetch: number;
  img_fetch: number;
  min_rel: number;
  img_min_rel: number;
  fuse_lex_weight: number;
  note_boost: number;
  rerank_pool: number;
  rerank_weight: number;
  fuzz_candidates: number;
  mmr_pool: number;
  mmr_lambda: number;
  search_log_cap: number;
  chunks: number;
  figures: number;
  docs: number;
  now_ms: number;
};

/** Per-hit ranker provenance; lex_rank null = semantic-only (bypasses the
 * MIN_REL cutoff). */
export type HitProv = {
  doc: string;
  page: number;
  idx: number;
  /** Final ranked score: the lex/sem blend as rescaled by the MaxSim rerank. */
  score: number;
  rel: number;
  bm25: number;
  lex_rank: number | null;
  sem_rank: number | null;
  sem_dist: number | null;
};

export type ImgProv = { doc: string; page: number; idx: number; sim: number };

/** One measured span of a search. `at_us` is an offset from the search's
 * start — shared by both tracks, which is what lets the flame chart draw the
 * text and image tracks' concurrency instead of implying a sequence. `depth`
 * nests a span under the enclosing one on the same track; the root is
 * implicit (the record's `total_us`), so unmeasured time reads as a gap. */
export type Span = {
  name: string;
  at_us: number;
  us: number;
  depth: number;
  /** 0 = text, 1 = image. */
  track: number;
};

/** One answered query from the server-side ring buffer. */
export type SearchRecord = {
  ts_ms: number;
  q: string;
  mode: string;
  kind: string;
  col: string;
  doc: string;
  offset: number;
  phase: string;
  total_us: number;
  spans: Span[];
  lex_n: number;
  sem_n: number;
  rel_killed: number;
  img_fetched: number;
  img_killed: number;
  img_top: number;
  img_floor: number;
  served: number;
  zero: boolean;
  text_hits: HitProv[];
  img_hits: ImgProv[];
};

export type LegibilitySummary = {
  mean: number;
  median: number;
  noisy_pct: number;
  scored: number;
  pages: number;
  worst: [number, number][];
};

/** Ingest performance persisted on the status file; every field optional —
 * docs from before metrics existed show "not recorded". */
export type IngestMetrics = {
  timings_ms?: Record<string, number>;
  pages?: number;
  ocr?: [number, number, number];
  chunks?: [number, number];
  figures?: [number, number];
  legibility?: LegibilitySummary;
  at: number;
};

/** One perf-view ingest row: the status file joined with title + pages. */
export type IngestRow = {
  doc: string;
  title: string;
  pages: number;
  state: DocState;
  stage?: string;
  done: number;
  total: number;
  updated: number;
  error?: string;
  metrics?: IngestMetrics;
};

/** One fjall keyspace's footprint (flattened fold::KeyspaceStats). */
export type KeyspaceMem = {
  name: string;
  disk_bytes: number;
  approx_len: number;
  sealed_memtables: number;
  pinned_filter_bytes: number;
  pinned_index_bytes: number;
};

/** The document corpus: counts plus on-disk footprint by source. Content is
 * streamed from disk; its resident cost appears as the indexes and caches.
 * emb_bytes is the exact embedding payload, resident inside the HNSW rows. */
export type CorpusMem = {
  docs: number;
  chunks: number;
  figures: number;
  emb_bytes: number;
  pdf_bytes: number;
  page_bytes: number;
  ocr_bytes: number;
  chunk_table_bytes: number;
  figure_table_bytes: number;
  model_dir_bytes: number;
};

/** One resident HNSW index (IndexMem with HnswSinkStats flattened in). */
export type IndexMem = {
  name: string;
  bytes: number;
  live: number;
  slots: number;
  free_slots: number;
  dim: number;
  dtype_bytes: number;
  m0: number;
  graph_bytes: number;
  map_entries: number;
  map_bytes: number;
  stale: boolean;
  per_vector_bytes: number;
};

export type CacheMem = { name: string; bytes: number; entries: number; warmed: boolean };

/** bytes null = opaque to Rust-side accounting (the CLIP ONNX session). */
export type ModelMem = { name: string; bytes: number | null; residency: string };

/** One fjall store (StoreMem with DbStats flattened in). ram_bytes is what
 * the store holds resident; disk figures are never summed into RAM. */
export type StoreMem = {
  name: string;
  ram_bytes: number;
  disk_bytes: number;
  journal_count: number;
  write_buffer_bytes: number;
  block_cache_capacity: number;
  block_cache_bytes: number;
  keyspaces: KeyspaceMem[];
};

/** Where the process's RAM goes. Estimates deliberately don't reconcile
 * with the host total; unaccounted_bytes carries the (signed) gap. */
export type MemoryBreakdown = {
  now_ms: number;
  /** resident_size — excludes compressed pages, so it can sit far below
   * footprint_bytes on an idle app. Reported, but not the denominator. */
  rss_bytes: number | null;
  corpus: CorpusMem;
  indexes: IndexMem[];
  caches: CacheMem[];
  models: ModelMem[];
  stores: StoreMem[];
  accounted_bytes: number;
  unaccounted_bytes: number | null;
  /** phys_footprint — the total everything else is measured against. */
  footprint_bytes: number | null;
  atlas_building: boolean;
};

/** Launch-screen status (desktop only): `app:status` events and the latched
 * `startup_status` command return this same shape. `done`/`total` are bytes,
 * and are zero except while a model is actually downloading. */
export type StartupStatus = {
  /** Matches the sequence in launch-model.ts; `ready` ends it. */
  step: "stores" | "reembed" | "layout" | "clip" | "vision" | "ready";
  detail: string;
  /** Bytes while a model downloads; chunks while `reembed` runs. */
  done: number;
  total: number;
};

export type IngestEvent = {
  doc: string;
  stage:
    | "log"
    | "ocr"
    | "clean"
    | "embed"
    | "figures"
    // one-time model fetch; `done`/`total` are bytes, not pages
    | "download"
    | "clip"
    | "indexing"
    | "done"
    | "error";
  done: number;
  total: number;
  message: string;
};

// --- librarian chat ---------------------------------------------------------

/** A doc/page the model actually saw, straight out of a tool result. */
export type ChatChip = { doc: string; title: string | null; page: number };

/** Sidecar NDJSON events, relayed verbatim by both hosts (web: SSE frames;
 * desktop: `chat:event`). The chat panel ignores members it has no use for,
 * so adding one here is non-breaking — `plan` in particular has been arriving
 * unread since the routing pre-pass landed. */
export type ChatEvent =
  | { e: "token"; text: string; replace?: boolean }
  | { e: "plan"; intent: string; approach: string; query: string; collection: string }
  | {
      e: "tool";
      name: string;
      status: "started" | "done";
      args?: Record<string, unknown>;
      summary?: string;
      hits?: ChatChip[];
      /** Retrieval quality from search_tool; absent on non-search tools. */
      confidence?: string;
      coverage?: number;
      top_bm25?: number;
      note?: string;
      /** ts_ms of this call's record in the perf search ring, for cross-link. */
      perf_ts?: number;
    }
  | { e: "done"; content: string; ms: number; model?: string }
  | { e: "cancelled" }
  | { e: "error"; message: string };

// --- agent provenance (client-side ring; see agent-log.ts) -----------------

/** One tool call, timed from event arrival in this tab. */
export type AgentTool = {
  name: string;
  args: Record<string, unknown>;
  /** ms after turn start when `started` arrived. */
  at_ms: number;
  /** started→done; null = never completed (turn ended mid-call). */
  ms: number | null;
  summary: string | null;
  hits: number;
  /** Distinct docs the call surfaced, in first-seen order. */
  docs: string[];
  chips: ChatChip[];
  confidence?: string;
  coverage?: number;
  top_bm25?: number;
  perf_ts?: number;
};

/** The schema-constrained routing pre-pass that precedes every turn. */
export type AgentPlan = {
  intent: string;
  approach: string;
  query: string;
  collection: string;
  /** turn start → plan event. */
  ms: number;
};

/** One chat turn as the perf view sees it. The sidecar keeps no ring of its
 * own, so every duration here is measured at event arrival in the browser. */
export type AgentTurn = {
  /** Monotonic; the expand key. */
  id: number;
  /** Date.now() at submit — directly comparable to SearchRecord.ts_ms. */
  ts_ms: number;
  prompt: string;
  conv: string;
  transport: "sse" | "tauri";
  outcome: "streaming" | "done" | "cancelled" | "error";
  error: string | null;
  plan: AgentPlan | null;
  tools: AgentTool[];
  /** submit → first token event. */
  ttft_ms: number | null;
  /** Token *events*, not model tokens: one delta can carry several. */
  deltas: number;
  chars: number;
  /** first token → last token. */
  stream_ms: number | null;
  /** submit → terminal event. */
  total_ms: number | null;
  /** done.ms — the model turn alone, excluding plan and host tool work. */
  sidecar_ms: number | null;
  model: string | null;
  content: string;
};

/** Mirror of the Rust atlas wire shapes (library-core atlas.rs). Compact
 * field names on the point/passage records are deliberate — the payload is
 * dominated by ~10-20k points. */
export type AtlasDoc = { id: string; title: string; collection: string; chunks: number };
/** One map dot: PCA position, doc index, theme id (-1 = none), neighborhood
 * doc-diversity, page, snippet. */
export type AtlasPoint = { x: number; y: number; d: number; c: number; e: number; p: number; s: string };
export type AtlasPassage = { d: number; p: number; s: string };
export type AtlasTheme = {
  id: number;
  size: number;
  ndocs: number;
  /** Local-model label; absent when the librarian probe was unavailable. */
  title?: string;
  terms: string[];
  top: AtlasPassage[];
};
export type AtlasTrailStep = { d: number; p: number; s: string; sim: number };
export type AtlasTrail = { c: number; steps: AtlasTrailStep[] };
export type Atlas = {
  fingerprint: { version: number; docs: number; chunks: number; hash: number };
  built_ms: number;
  build_ms: number;
  docs: AtlasDoc[];
  points: AtlasPoint[];
  themes: AtlasTheme[];
  trails: AtlasTrail[];
};
/** Envelope from /api/atlas (web) and the `atlas` command (desktop). */
export type AtlasResponse =
  | { status: "ready"; atlas: Atlas; rebuilding?: boolean }
  | { status: "building"; since: number; stage: string };
