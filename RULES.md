# `rotor_tree` Generation Rules

Summary of every rule currently enforced by `targets/examples/rotor_tree.rs`.

## Lineage & Slots
- The grammar picks the number of lineage blocks (bounded by `--depth`) and 0 to 4 forks for each lineage slot.
- Each lineage block is labeled `<slot>a` and builds on the previous lineage block, or genesis `0` for the first.
- Slots between consecutive lineage blocks are randomly skipped (`1/4` chance per step) while keeping every gap strictly smaller than `--slot-max`.
- Every lineage block is finalized except the tip, which is left as an unfinalized open tip in `1/3` of scenarios.

## Forks
- Each lineage slot gets 0 to 4 forks labeled `<slot>b` onward, and each skipped slot gets 0 to 5 forks (weighted: 0 a third of the time, 1 two-ninths, and 2–5 one-ninth each).
- Half the time a fork builds on the previous lineage block, and the other half it builds on any earlier lineage block or fork.
- Forks are never finalized.

## Dead Blocks
- Each non-finalized block (any fork or an open tip) is marked `dead` with `1/4` probability, meaning its footer declares a wrong bank hash.
- Finalized lineage blocks are never dead.

## Fast Leader Handover (FLH)
- Only blocks at a leader window start (`slot > 0` and `slot % 4 == 0`) can use FLH.
- With `1/2` probability, an eligible window-start block picks an `optimistic_parent` from existing blocks satisfying `parent_slot <= opt_slot < slot` and `opt != parent` (preferring dead or non-canonical fork candidates half the time when available).

## Certificates (`NOTAR`, `NOTAR_FALLBACK`, `FINAL`, `FINAL_FAST`, `SKIPPED`)
- Every finalized lineage block is directly finalized unless randomly omitted (`1/4` chance for implied finalization), except the last finalized block and any block needed to keep the next slot inside `--slot-max` are always directly finalized.
- Half of directly finalized lineage blocks use one-round `FINAL_FAST` (without a separate `NOTAR`), and the other half use slow `NOTAR` + `FINAL`.
- Every gap slot before a finalized block receives a `SKIPPED` certificate.
- A directly finalized slot (`FINAL` or `FINAL_FAST`) forbids any conflicting `NOTAR_FALLBACK` certificate.
- An implied-finalized lineage block (finalized without `FINAL` or `FINAL_FAST`) keeps `NOTAR` half the time and switches to `NOTAR_FALLBACK` the other half.
- An eligible alive open tip gets `NOTAR` (`1/4`), `NOTAR_FALLBACK` (`1/4`), or no certificate (`1/2`).
- Each eligible non-dead fork in a slot without `FINAL` or `FINAL_FAST` gets `NOTAR_FALLBACK` with `1/2` probability, capped at 1 conflicting `NOTAR_FALLBACK` alongside a `NOTAR` or 4 total `NOTAR_FALLBACK` blocks without one.
- A block is only eligible for a certificate if it is not dead, its parent is genesis or certified (`NOTAR`, `NOTAR_FALLBACK`, or `FINAL_FAST`), and either `slot == parent_slot + 1` or `slot` is a window start (`1` or `slot % 4 == 0`) with every gap slot in between `SKIPPED`.

## Turbine Delivery & Repair
- Each block uses one turbine mode: full delivery (`TURBINE`), split (`TURBINE_PREFIX` + `TURBINE_SUFFIX`), partial (`TURBINE_PARTIAL`), or omitted (no turbine action).
- A lineage block never omits turbine, and can use `TURBINE_PARTIAL` only when it is repairable.
- A fork can always use `TURBINE_PARTIAL`, and can omit turbine only when it is repairable or certified with `NOTAR_FALLBACK`.
- FLH blocks bias toward `Split`, while non-FLH blocks bias toward `Full`.
- Every finalized lineage block is repairable (`REPAIR`).
- An open tip is repairable with `1/2` probability, and a skipped slot with forks picks one random fork to be repairable with `1/2` probability.
- At most one version per slot is repairable, and a fork sharing a slot with a lineage block is never repairable.

## Action Delivery & Ordering
- Each block emits its turbine action(s), `REPAIR`, and certificates according to its flags, and every skipped slot before a finalized block emits `SKIPPED`.
- All actions are randomly shuffled and released in that shuffled order as soon as their readiness gates are met:
  - **Window gate**: `slot < root + slot_max`, where `root` is the deepest finalized block (`FINAL` or `FINAL_FAST`) whose lineage prefix has been delivered in full by turbine or made repairable. (Prevents sending slots that rotor would immediately drop as out-of-window.)
  - **Fork turbine gate**: a fork's `TURBINE*` action waits for its slot's lineage block to finish full turbine delivery *only* when that lineage block is **not** repairable. (Otherwise fork shreds arriving first could occupy/duplicate the slot with no way to recover the unrepairable lineage block. In all finalized slots and repairable open tips—as well as skipped slots—fork shreds do **not** wait and freely race ahead of lineage shreds.)
  - **Lineage certificate gate**: a lineage block's `FINAL`, `FINAL_FAST`, `NOTAR`, or `NOTAR_FALLBACK` waits until that block and every earlier lineage block has emitted at least one turbine batch (`TURBINE`, `TURBINE_PARTIAL`, `TURBINE_PREFIX`, or `TURBINE_SUFFIX`) and is either delivered in full or repairable. (A cluster cannot certify a chain before broadcasting its shreds, and an unrepairable open tip certified before delivery would stall waiting on refused repair. Fork `NOTAR_FALLBACK` certificates are **not** gated and can arrive before any shreds.)
  - **Skip gate**: a `SKIPPED` action waits until a `FINAL` or `FINAL_FAST` for a later slot has been emitted.
- A split block counts as delivered in full only after both `TURBINE_PREFIX` and `TURBINE_SUFFIX` have been emitted; `TURBINE_PARTIAL` never counts as full delivery.
- Everything not constrained above stays freely shuffled: out-of-order slots within the window, `TURBINE_SUFFIX` before `TURBINE_PREFIX`, `REPAIR` before or after turbine/certs, `FINAL` before `NOTAR`, certificates arriving between `TURBINE_PREFIX` and `TURBINE_SUFFIX`, and fork `NOTAR_FALLBACK` before shreds.

## Replay Expectations
- A block gets `replay: "yes"` only if it is a lineage block with no dead ancestors that is either finalized or un-forked and repairable.
- Every fork, every descendant of a dead block, and every unfinalized lineage block without guaranteed delivery gets `replay: "maybe"`.

## Tree Printout Legend

Each line printed by `rotor_tree` shows `<slot><version>` (`a` for lineage, `b` onward for forks) or `<slot>  SKIPPED`, followed by any applicable tags:

| Tag | Meaning |
| --- | --- |
| `TURBINE` | Full turbine delivery in one action (`TURBINE`). |
| `TURBINE(SPLIT)` | Split delivery across `TURBINE_PREFIX` and `TURBINE_SUFFIX` (independently shuffled). |
| `TURBINE(PARTIAL)` | Incomplete subset of shreds (`TURBINE_PARTIAL`); cannot complete without `REPAIR`. |
| *(no `TURBINE` tag)* | Turbine omitted completely (forks only, when `REPAIR` or `NF` is set). |
| `FLH(opt=<node>)` | Window-start Fast Leader Handover starting optimistically on `<node>` before `UpdateParent`. |
| `FINAL` | Directly slow-finalized (`NOTAR` + `FINAL`). |
| `FF` | Directly fast-finalized in one round (`FINAL_FAST`, no separate `NOTAR`). |
| `NOTAR` | `NOTAR` certificate only (implied-finalized lineage block or certified open tip). |
| `NF` | `NOTAR_FALLBACK` certificate (implied-finalized lineage block, open tip, or fork). |
| *(no cert tag)* | Uncertified block (open tip or fork). |
| `REPAIR` | Repair enabled at the block's `REPAIR` action; without it, repair requests for this block are refused. |
| `DEAD` | Non-finalized block with a wrong footer bank hash. |
| `SKIPPED` | Gap slot before a finalized block receiving a `SKIPPED` certificate. |
| `(parent <node>)` | Explicit parent label shown for a lineage block printed below one or more `SKIPPED` slots. |
