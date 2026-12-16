//! The transport with a path scheme of its own: a `Node` mounted on a router.
//!
//! The node publishes a broadcast at the exact path `demo/hello` with
//! `Node::publish_at`, outside the default `live/<id>/<name>` convention.
//! Every peer whose session grant lets it subscribe there can read it.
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
