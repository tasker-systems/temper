<!-- GENERATED — do not edit. Emitted from the built binary's `--help` by scripts/emit-cli-reference.py; see .github/scripts/check-cli-reference-drift.sh. -->

# `temper trail`

Read the event trail (append-only history) of a graph element — a resource node or a relationship edge.

```text
Read the event trail (append-only history) of a graph element — a resource node or a relationship edge.

Wraps the same access-gated ledger read the web UI's trail rail uses (`GET /api/graph/elements/{kind}/{id}/trail`): a time-ordered list of the events that produced and mutated the element, each with its actor, timestamp, confidence, and replay-sufficient payload. An element you cannot read (or that does not exist) yields an empty trail, never an error. For the newest position of many elements in one call, use `temper graph positions`.

A resource's trail holds the events that name the resource itself, so its last event id and its event count move only on: the resource's create, update, finalize, reblock, move, reassignment and delete (`resource_created`, `resource_updated`, `resource_finalized`, `resource_reblocked`, `resource_rehomed`, `resource_departed`, `resource_reassigned`, `resource_deleted`); a write to one of its content blocks (`block_created`, `block_mutated`, `block_provenance_annotated`, `citation_audited`); a property write on it, an `open_meta` or managed key set or cleared (`property_set`, `property_unset`) or a facet set (`property_asserted`); and a data artifact committed on it (`data_artifact_committed`).

An edge is its own element. Asserting, retyping, reweighting or retracting an edge, or setting or retracting one of its facets (`property_retracted`), moves the edge's trail (`temper trail edge <id>`) and leaves the trails of the resources it connects unchanged.

Blob, context, shape and cognitive-map events, administrative events and received webhooks are on no resource's trail. So a cognitive map's charter resource, which cognitive-map events create and rewrite, shows neither act on its trail. Of the administrative acts, only a field scrub moves a resource's trail: it clears the field with the ordinary `resource_updated`, `property_set` and `property_unset` events.

Usage: temper trail [OPTIONS] <KIND> <REF>

Arguments:
  <KIND>
          Which element to trail: `node` (a resource) or `edge` (a relationship)
          
          [possible values: node, edge]

  <REF>
          The element, by ref: a resource ref (UUID or decorated `slug-<uuid>`) for a node, or the edge's UUID for an edge. Only the trailing UUID is used

Options:
      --vault <VAULT>
          Path to vault (overrides TEMPER_VAULT and auto-detection)

      --format <FORMAT>
          Output format: json | toon (default: toon on a TTY, json otherwise). Precedence: --format → TEMPER_FORMAT → cli.format config → TTY default

      --embed-threads <N>
          ONNX intra-op threads for embedding. `0` = let ONNX Runtime decide. Default: this machine's performance-core count (NOT its total core count — efficiency cores measurably slow the batch down). Precedence: --embed-threads → TEMPER_ONNX_INTRA_THREADS → detected → 1

      --color <COLOR>
          Color output: auto | always | never (default: auto). Precedence: --color → TEMPER_COLOR → cli.color config → NO_COLOR → auto

  -h, --help
          Print help (see a summary with '-h')
```
