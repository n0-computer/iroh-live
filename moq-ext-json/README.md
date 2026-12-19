# moq-ext-json

A writer for latest-value JSON tracks that stamps each update itself.

A [`moq-json`](https://github.com/moq-dev/moq) snapshot track on a timed track
needs a timestamp on every update, and a group must start later than the group
before it. `ValueWriter` takes the stamp from the moq clock, and moves it one
tick of the track's timescale past the previous stamp when the clock has not
advanced, so two updates in the same millisecond both succeed. Clones share
the track and the stamps, and the last clone to drop finishes the track.
`ValueWriter::with_opts` takes a `ValueOpts` for the track's priority,
compression and refresh and the snapshot codec options, and
`ValueWriter::from_track` wraps a timed track made elsewhere.

```rust
use moq_ext_json::ValueWriter;

# fn main() -> Result<(), Box<dyn std::error::Error>> {
let broadcast = moq_net::broadcast::Info::new().produce();
let latency = ValueWriter::<u64>::new(&broadcast, "latency")?;
latency.update(&150)?;
latency.update(&160)?;
# Ok(())
# }
```

`iroh_live_node::PublishBuilder::build_value` and
`moq_ext_publisher::LocalBroadcast::value_track` build a `ValueWriter`, and
the `iroh-live` facade re-exports it. The wire format is moq-json's, so
readers use `moq_json::snapshot::Consumer`.

## Features

None.
