/*
 * SemVer and workspace target definitions for version synchronization.
 * Owned by: crates/cli
 */

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        let s = if let Some(stripped) = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
        {
            stripped
        } else {
            trimmed
        };

        let parts: Vec<&str> = s.split('.').collect();
        if parts.len() != 3 {
            return Err(format!(
                "Invalid SemVer string '{}'. Expected format: X.Y.Z (e.g. 0.1.13)",
                text
            ));
        }

        let major = parts[0]
            .parse::<u32>()
            .map_err(|_| format!("Invalid major version '{}'", parts[0]))?;
        let minor = parts[1]
            .parse::<u32>()
            .map_err(|_| format!("Invalid minor version '{}'", parts[1]))?;
        let patch = parts[2]
            .parse::<u32>()
            .map_err(|_| format!("Invalid patch version '{}'", parts[2]))?;

        Ok(SemVer {
            major,
            minor,
            patch,
        })
    }

    pub fn bump_patch(&self) -> Self {
        SemVer {
            major: self.major,
            minor: self.minor,
            patch: self.patch + 1,
        }
    }

    pub fn bump_minor(&self) -> Self {
        SemVer {
            major: self.major,
            minor: self.minor + 1,
            patch: 0,
        }
    }

    pub fn bump_major(&self) -> Self {
        SemVer {
            major: self.major + 1,
            minor: 0,
            patch: 0,
        }
    }

    pub fn format(&self) -> String {
        format!("{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub struct TargetFile {
    pub path: &'static str,
    pub description: &'static str,
}

pub const TARGET_FILES: &[TargetFile] = &[
    TargetFile {
        path: "Cargo.toml",
        description: "Root Cargo workspace package version",
    },
    TargetFile {
        path: "crates/core/src/config/schema.rs",
        description: "Core configuration default server version",
    },
    TargetFile {
        path: "ui/package.json",
        description: "Vite Web UI package manifest",
    },
    TargetFile {
        path: "ui/package-lock.json",
        description: "Vite Web UI package-lock",
    },
    TargetFile {
        path: "ui/src/pages/Settings.tsx",
        description: "Settings page UI fallback version",
    },
    TargetFile {
        path: "install.ps1",
        description: "PowerShell installation script LatestTag",
    },
    TargetFile {
        path: "install.sh",
        description: "POSIX shell installation script LATEST_TAG",
    },
    TargetFile {
        path: "README.md",
        description: "Root documentation, badges, and binary links",
    },
    TargetFile {
        path: "docs/api.md",
        description: "API documentation version badge",
    },
    TargetFile {
        path: "docs/building.md",
        description: "Build documentation version badge",
    },
    TargetFile {
        path: "docs/configuration.md",
        description: "Configuration documentation and container tags",
    },
];

/// Extracts the workspace package version from root Cargo.toml.
pub fn extract_current_version(cargo_toml_content: &str) -> Option<String> {
    let ws_pos = cargo_toml_content.find("[workspace.package]")?;
    let slice = &cargo_toml_content[ws_pos..];

    let ver_key = "version = \"";
    let key_pos = slice.find(ver_key)?;
    let start = key_pos + ver_key.len();
    let rest = &slice[start..];
    let end = rest.find('"')?;

    Some(rest[..end].to_string())
}

/// Replaces all occurrences of needle with replacement and returns new string + count.
pub fn replace_all(content: &str, needle: &str, replacement: &str) -> (String, usize) {
    if needle.is_empty() || content.len() < needle.len() {
        return (content.to_string(), 0);
    }

    let count = content.matches(needle).count();
    if count == 0 {
        return (content.to_string(), 0);
    }

    let replaced = content.replace(needle, replacement);
    (replaced, count)
}
