# Shared files of the form `blocks.v1`, version 4.0

Made-up flows and messages. App, server and cell test against the same files.
They are copied as they are; a change is made in the form, not here.

- `messages.json` and the other lists of cases: the exact messages and answers.
- `flow-*.json`: the flows the cases name (`sample-flow` is `flow-state.json`,
  `other-flow` is `flow-step-failed.json`, `read-project` is
  `flow-read-project.json`).
- `pairs.json`: what the form's reference server says one after the other about
  one run: to `where` and to the same start after it, and to a report, also
  sent again later. Out of 11,224 different pairs of 24 flows, those that
  differ in kind; `change` marks the ones `blocks_pairs.rs` makes its changes
  on. The form's checker accepts 22 of the flows, and they were published like
  any other. It doesn't take `ends-with-a-field` and `ends-at-the-first`: a
  block that has only `stopped` never sets a field, and no block after it is
  reached if it is the first. Those two were put into the reference server
  without it. A field for the id
  of a run needs a step of piece 2 that fills it, so the flow with one,
  `run-of-an-action`, is of piece 2.
- `names.json`: what comes with a block, one case for each kind of step the
  form's shape allows, with all its fields, by itself and in a part. Wherever
  the flow chooses the names, it chose the names of fields. The parts,
  settings and texts are those the reference server hands out. Only shape and
  names are right; no such flow would make sense.
