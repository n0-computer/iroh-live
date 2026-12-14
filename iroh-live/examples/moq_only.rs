//! The transport with a path scheme of its own: a `Node` mounted on a router.
//!
//! The node takes any path and any grant. An application with its own paths
//! publishes with `Node::publish_at`, or names its broadcasts with a
//! `PathConvention` of its own, and gets the same sessions, route table and
//! relays. This one serves a broadcast at a path of its own, `demo/hello`, to
//! every session its grant covers.
//!
//! Run it with `cargo run -p iroh-live --example moq_only`.

use iroh::protocol::Router;
use iroh_live::{EndpointConfig, Node, NodeConfig, Publication};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt::init();
    // `EndpointConfig` is optional too: any endpoint built with `MoqPreset`
    // or a preset of your own will do.
    let endpoint = EndpointConfig::from_env()?.bind().await?;
    // The default config lets peers subscribe to anything and publish
    // nothing. Set a policy to let them publish somewhere.
    let node = Node::new(endpoint.clone(), NodeConfig::default());
    let router = node.mount(Router::builder(endpoint.clone())).spawn();

    // An empty broadcast in the route table. A real one writes tracks into
    // `publication.broadcast()`.
    let _publication: Publication = node.publish_at("demo/hello").build()?;
    println!("serving demo/hello as {}", endpoint.id());

    tokio::signal::ctrl_c().await?;
    // Shuts the mounted node down, then closes the endpoint.
    router.shutdown().await?;
    Ok(())
}
