# `rotor_tree` Generation Rules

Simple summary of every rule currently enforced by `targets/examples/rotor_tree.rs` (one rule per sentence).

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
- With `1/2` probability, an eligible window-start block picks an `optimistic_parent` from existing blocks satisfying `parent_slot <= opt_slot < slot` and `opt != parent`.
- Half of FLH blocks include a valid optimistic prefix transaction (`flh_tx: true`) before `UpdateParent`.

## Turbine Delivery (`TURBINE`, `TURBINE_PREFIX`/`TURBINE_SUFFIX`, `TURBINE_PARTIAL`, omitted)
- Each block uses one turbine mode: full (`TURBINE`), split FLH (`TURBINE_PREFIX` + `TURBINE_SUFFIX`), partial (`TURBINE_PARTIAL`), or omitted (no turbine action).
- A lineage block can use `TURBINE_PARTIAL` only when it is repairable, and can omit turbine only when it is finalized or both repairable and certified (`NOTAR` or `NOTAR_FALLBACK`).
- A fork can always use `TURBINE_PARTIAL`, and can omit turbine only when it is repairable or certified with `NOTAR_FALLBACK`.
- Non-FLH blocks that can omit turbine choose omitted (`1/4`), `TURBINE_PARTIAL` (`1/4`), or `TURBINE` (`1/2`); those that can only go partial choose `TURBINE_PARTIAL` (`1/4`) or `TURBINE` (`3/4`).
- FLH blocks choose split (`1/2` when partial/omitted is allowed, `2/3` otherwise), with the remaining probability split across `TURBINE`, `TURBINE_PARTIAL`, and omitted as eligible.

## Certificates (`NOTAR`, `NOTAR_FALLBACK`, `FINAL`, `FINAL_FAST`, `SKIPPED`)
- Every finalized lineage block is directly finalized unless randomly omitted (`1/4` chance for implied finalization), except the last finalized block and any block needed to keep the next slot inside `--slot-max` are always directly finalized.
- Half of directly finalized lineage blocks use one-round `FINAL_FAST` (without a separate `NOTAR`), and the other half use slow `NOTAR` + `FINAL`.
- Every gap slot before a finalized block receives a `SKIPPED` certificate.
- A directly finalized slot (`FINAL` or `FINAL_FAST`) forbids any conflicting `NOTAR_FALLBACK` certificate.
- An implied-finalized lineage block (finalized without `FINAL` or `FINAL_FAST`) keeps `NOTAR` half the time and switches to `NOTAR_FALLBACK` the other half.
- An eligible alive open tip gets `NOTAR` (`1/4`), `NOTAR_FALLBACK` (`1/4`), or no certificate (`1/2`).
- Each eligible non-dead fork in a slot without `FINAL` or `FINAL_FAST` gets `NOTAR_FALLBACK` with `1/2` probability, capped at 1 conflicting `NOTAR_FALLBACK` alongside a `NOTAR` or 4 total `NOTAR_FALLBACK` blocks without one.
- A block is only eligible for a certificate if it is not dead, its parent is genesis or certified (`NOTAR`, `NOTAR_FALLBACK`, or `FINAL_FAST`), and either `slot == parent_slot + 1` or `slot` is a window start (`1` or `slot % 4 == 0`) with every gap slot in between `SKIPPED`.

## Repair
- Every finalized lineage block is repairable (`REPAIR`).
- An open tip is repairable with `1/2` probability, and a skipped slot with forks picks one random fork to be repairable with `1/2` probability.
- At most one version per slot is repairable, and a fork sharing a slot with a lineage block is never repairable.

## Action Delivery & Ordering
- Each block emits its turbine action(s) (`TURBINE`, `TURBINE_PREFIX` and `TURBINE_SUFFIX`, `TURBINE_PARTIAL`, or none), plus `REPAIR`, `NOTAR`, `NOTAR_FALLBACK`, `FINAL`, and `FINAL_FAST` according to its flags, and every skipped slot emits `SKIPPED`.
- All actions are shuffled and released once they fall within `--slot-max` slots of the deepest finalized block whose lineage prefix has been delivered in full by turbine or made repairable.
- A split FLH block counts as delivered in full only after both `TURBINE_PREFIX` and `TURBINE_SUFFIX` have been emitted, while `TURBINE_PARTIAL` does not count as full delivery.
- A fork's turbine action waits for its slot's lineage block's full turbine delivery whenever that lineage block is not repairable.
- A lineage block's `FINAL`, `FINAL_FAST`, `NOTAR`, or `NOTAR_FALLBACK` waits until that block and every earlier lineage block has been delivered in full by turbine or is repairable.
- A `SKIPPED` action waits until a `FINAL` or `FINAL_FAST` for a later slot has been emitted.

## Replay Expectations
- A block gets `replay: "yes"` only if it is a lineage block with no dead ancestors that is either finalized or un-forked, repairable, and not both uncertified and omitted from turbine.
- Every fork, every descendant of a dead block, and every unfinalized lineage block without guaranteed delivery gets `replay: "maybe"`.
