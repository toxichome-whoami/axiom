/*
 * BlobCommands clap subcommand definitions.
 * Owned by: crates/cli
 */

use clap::Subcommand;

#[derive(Subcommand, Debug, Clone)]
pub enum BlobCommands {
    /// Storage cluster telemetry and usage statistics
    Stats,
    /// Storage-wide cryptographic integrity audit (verifies BLAKE3 hashes)
    Scrub,
    /// Manually trigger expired object cleanup (TTL sweep)
    Sweep,
    /// Manage blob storage namespaces and quotas
    Ns {
        #[command(subcommand)]
        command: BlobNsCommands,
    },
    /// Cryptographically verify blob integrity on disk
    Verify {
        #[arg(
            value_name = "NAMESPACE",
            help = "Storage namespace (positional or via -n/--ns)"
        )]
        namespace: Option<String>,
        #[arg(
            short = 'n',
            long = "ns",
            alias = "namespace",
            value_name = "NAMESPACE",
            help = "Storage namespace"
        )]
        namespace_flag: Option<String>,
        #[arg(
            value_name = "KEY",
            help = "Object key/path (positional or via -k/--key)"
        )]
        object_key: Option<String>,
        #[arg(
            short = 'k',
            long = "key",
            value_name = "KEY",
            help = "Object key (path)"
        )]
        key_flag: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum BlobNsCommands {
    /// List all storage namespaces and quotas
    #[command(alias = "ls")]
    List,
    /// Inspect metadata and settings for a specific namespace
    Get {
        #[arg(
            value_name = "NAME",
            help = "Namespace name (positional or via -n/--name)"
        )]
        name: Option<String>,
        #[arg(
            short = 'n',
            long = "name",
            value_name = "NAME",
            help = "Namespace name"
        )]
        name_flag: Option<String>,
    },
    /// Query live storage quota headroom and consumption statistics
    Usage {
        #[arg(
            value_name = "NAME",
            help = "Namespace name (positional or via -n/--name)"
        )]
        name: Option<String>,
        #[arg(
            short = 'n',
            long = "name",
            value_name = "NAME",
            help = "Namespace name"
        )]
        name_flag: Option<String>,
    },
    /// Create a new storage namespace
    #[command(alias = "add")]
    Create {
        #[arg(
            value_name = "NAME",
            help = "Namespace name (positional or via -n/--name)"
        )]
        name: Option<String>,
        #[arg(
            short = 'n',
            long = "name",
            value_name = "NAME",
            help = "Namespace name"
        )]
        name_flag: Option<String>,
        #[arg(
            short = 'b',
            long = "bytes",
            alias = "max-bytes",
            alias = "size",
            value_name = "BYTES",
            help = "Maximum storage quota in bytes (e.g. 1073741824 for 1GB)"
        )]
        max_bytes: Option<u64>,
        #[arg(
            short = 'p',
            long = "public",
            help = "Expose namespace publicly without authentication"
        )]
        public: bool,
    },
    /// Update an existing namespace quota, visibility, or rename it
    Update {
        #[arg(
            value_name = "NAME",
            help = "Current namespace name (positional or via -n/--name)"
        )]
        name: Option<String>,
        #[arg(
            short = 'n',
            long = "name",
            value_name = "NAME",
            help = "Current namespace name"
        )]
        name_flag: Option<String>,
        #[arg(
            short = 'N',
            long = "new-name",
            alias = "rename",
            value_name = "NEW_NAME",
            help = "New namespace name"
        )]
        new_name: Option<String>,
        #[arg(
            short = 'b',
            long = "bytes",
            alias = "max-bytes",
            value_name = "BYTES",
            help = "New maximum storage quota in bytes (0 = unlimited)"
        )]
        max_bytes: Option<u64>,
        #[arg(
            short = 'p',
            long = "public",
            help = "Update public visibility (true or false)"
        )]
        public: Option<bool>,
    },
    /// Delete a namespace and all contained objects
    #[command(alias = "remove", alias = "rm")]
    Delete {
        #[arg(
            value_name = "NAME",
            help = "Namespace name (positional or via -n/--name)"
        )]
        name: Option<String>,
        #[arg(
            short = 'n',
            long = "name",
            value_name = "NAME",
            help = "Namespace name"
        )]
        name_flag: Option<String>,
    },
}
