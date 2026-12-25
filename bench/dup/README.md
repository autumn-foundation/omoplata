# Precision of `omo dup`

Replays past pull requests of this repository as if every two had been in flight
together, and lists what `omo dup` would flag (ADR-0038).

* `changes.txt`: the pull requests, as `<number>=<base>..<head>`. #65, #67, #69
  and #70 are left out because #66 contains them.
* `labels.tsv`: every flag at the default threshold, judged `correct` if both
  sides do the same job, so that one should have reused or dropped its version.

To list the flags again and see which ones have no label yet:

```sh
git fetch origin '+refs/pull/*/head:refs/prs/*'
cargo run --release -p omoplata-sem --example dup_history -- . 0.85 \
  $(cat bench/dup/changes.txt) > /tmp/flags.tsv
diff <(tail -n +2 bench/dup/labels.tsv | cut -f2-6) /tmp/flags.tsv
```

Put `--show` after the threshold to print both definitions under each flag.
