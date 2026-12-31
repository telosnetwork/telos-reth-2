//! Stamps the Telos binary with its source and build metadata.

fn main() -> Result<(), Box<dyn std::error::Error>> {
    reth_node_version_build::emit_version_metadata()
}
