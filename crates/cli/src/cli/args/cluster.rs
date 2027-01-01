/*
 * ClusterCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum ClusterCommands {
    /// Display local node identity, cluster secret, and peer connectivity status
    Status,

    /// List all registered peer nodes in the cluster mesh
    #[command(alias = "list", alias = "ls")]
    Peers,

    /// Connect/add a remote cluster peer node
    #[command(alias = "add")]
    Connect {
        #[arg(
            value_name = "TARGET_URL",
            help = "Remote peer URL (positional or via -t/--target/--peer-url)"
        )]
        target_url: Option<String>,

        #[arg(
            short = 't',
            long = "target",
            alias = "peer-url",
            value_name = "URL",
            help = "Remote peer URL (e.g. http://10.0.0.2:4500)"
        )]
        url_flag: Option<String>,

        #[arg(short, long, help = "Shared cluster secret for mutual authentication")]
        secret: String,
    },

    /// Disconnect and unregister a peer node from the cluster mesh
    #[command(alias = "disconnect", alias = "delete", alias = "rm")]
    Remove {
        #[arg(
            value_name = "NODE_ID",
            help = "Node ID of the peer to remove (positional or via -i/--id)"
        )]
        node_id: Option<String>,

        #[arg(
            short = 'i',
            long = "id",
            alias = "node-id",
            value_name = "NODE_ID",
            help = "Node ID of the peer to remove"
        )]
        id_flag: Option<String>,
    },

    /// Update configuration for an existing registered peer node
    Update {
        #[arg(
            value_name = "NODE_ID",
            help = "Node ID of the peer to update (positional or via -i/--id)"
        )]
        node_id: Option<String>,

        #[arg(
            short = 'i',
            long = "id",
            alias = "node-id",
            value_name = "NODE_ID",
            help = "Node ID of the peer to update"
        )]
        id_flag: Option<String>,

        #[arg(short, long, help = "Updated peer display moniker")]
        moniker: Option<String>,

        #[arg(
            short = 't',
            long = "target",
            alias = "peer-url",
            value_name = "URL",
            help = "Updated peer URL endpoint"
        )]
        url: Option<String>,

        #[arg(short, long, help = "Updated shared secret")]
        secret: Option<String>,
    },

    /// Send a live ping probe to verify connectivity and measure latency to a peer node
    Ping {
        #[arg(
            value_name = "NODE_ID",
            help = "Node ID of the peer to ping (positional or via -i/--id)"
        )]
        node_id: Option<String>,

        #[arg(
            short = 'i',
            long = "id",
            alias = "node-id",
            value_name = "NODE_ID",
            help = "Node ID of the peer to ping"
        )]
        id_flag: Option<String>,
    },

    /// Update the local node's cluster moniker
    Moniker {
        #[arg(
            value_name = "MONIKER",
            help = "New moniker for this local cluster node (positional or via -m/--moniker)"
        )]
        moniker: Option<String>,

        #[arg(
            short = 'm',
            long = "moniker",
            value_name = "MONIKER",
            help = "New moniker for this local cluster node"
        )]
        moniker_flag: Option<String>,
    },
}
