// Copyright (c) 2023-2026 ParadeDB, Inc.
// SPDX-License-Identifier: AGPL-3.0-or-later

//! Read-only comparison for a dedicated cluster prefix. Quiesce writers, merges
//! and readers first. Include retained backups, replicas and PITR generations.
//! S3 age by itself cannot establish whether a generation is still reachable.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::Args;
use fleet::CHUNK_SIZE;
use futures::TryStreamExt;
use object_store::{ObjectMeta, ObjectStore, path::Path};

/// Report stable, unreferenced objects. Never delete or mutate the bucket.
#[derive(Args)]
pub struct Inventory {
    /// PostgreSQL system identifier owning this dedicated bucket prefix.
    #[arg(long)]
    system_id: u64,
    /// Current inventory.sql output. Repeat for every database, including template1.
    #[arg(long, required = true)]
    roots: Vec<PathBuf>,
    /// Extra inventory.sql outputs for retained backups, replicas and PITR.
    #[arg(long)]
    retain: Vec<PathBuf>,
    /// Ignore generations written at or after this Unix timestamp (seconds).
    #[arg(long)]
    before: i64,
}

const SHORT_ID_LEN: usize = 8;
const FULL_ID_LEN: usize = 32;

fn valid_id(id: &str, len: usize) -> bool {
    id.len() == len
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Default)]
struct Roots {
    databases: BTreeSet<u32>,
    exported: BTreeSet<u32>,
    prefixes: BTreeSet<String>,
}

impl Roots {
    fn add(&mut self, file: &str, owner: u64, before: Option<i64>) -> Result<()> {
        let mut lines = file.lines();
        let header = lines.next().context("missing inventory header")?;
        let parts = header.split(' ').collect::<Vec<_>>();
        let ["PDB1", system_id, database, taken, databases] = parts.as_slice() else {
            anyhow::bail!("invalid inventory header");
        };
        ensure!(
            system_id.parse::<u64>()? == owner,
            "unexpected PostgreSQL system identifier"
        );
        let database: u32 = database.parse()?;
        let databases = databases
            .split(',')
            .map(str::parse::<u32>)
            .collect::<Result<BTreeSet<_>, _>>()?;
        ensure!(
            databases.contains(&database),
            "database absent from inventory"
        );
        let timestamp = taken.parse::<i64>()?;
        if let Some(cutoff) = before {
            ensure!(
                cutoff > 0 && cutoff < timestamp,
                "cutoff must precede every current inventory"
            );
            if self.databases.is_empty() {
                self.databases = databases;
            } else {
                ensure!(
                    self.databases == databases,
                    "database list changed between inventories"
                );
            }
            ensure!(
                self.exported.insert(database),
                "duplicate database inventory"
            );
        }
        let trailer = lines
            .next_back()
            .and_then(|line| line.strip_prefix("END "))
            .context("partial inventory")?;
        let mut count = 0;
        for prefix in lines {
            ensure!(valid_id(prefix, SHORT_ID_LEN), "malformed segment prefix");
            // index_info exposes short IDs. Retain all collisions.
            self.prefixes.insert(prefix.to_owned());
            count += 1;
        }
        ensure!(trailer.parse::<usize>()? == count, "incomplete inventory");
        Ok(())
    }
}

fn managed_chunk(suffix: &str) -> bool {
    let Some((component, part)) = suffix.split_once('.') else {
        return false;
    };
    matches!(
        component,
        "idx"
            | "pos"
            | "fast"
            | "fieldnorm"
            | "pnorm"
            | "bmap"
            | "term"
            | "vec"
            | "centroids"
            | "stats"
            | "ctid_map"
            | "xmin"
    ) && part.parse::<u64>().is_ok_and(|n| n.to_string() == part)
}

type Generations = BTreeMap<String, BTreeMap<Path, ObjectMeta>>;

async fn candidates(store: &dyn ObjectStore, roots: &Roots, before: i64) -> Result<Generations> {
    let path = Path::from("segments");
    let mut listing = store.list(Some(&path));
    let mut result = Generations::new();
    let mut skip = BTreeSet::new();
    while let Some(object) = listing.try_next().await? {
        let Some((id, suffix)) = object
            .location
            .as_ref()
            .strip_prefix("segments/")
            .and_then(|key| key.split_once('.'))
        else {
            continue;
        };
        if !valid_id(id, FULL_ID_LEN)
            || roots.prefixes.contains(&id[..SHORT_ID_LEN])
            || skip.contains(id)
        {
            continue;
        }
        if !managed_chunk(suffix)
            || object.last_modified.timestamp() >= before
            || object.size == 0
            || object.size > CHUNK_SIZE as u64
            || object.e_tag.is_none()
        {
            skip.insert(id.to_owned());
            result.remove(id);
            continue;
        }
        result
            .entry(id.to_owned())
            .or_default()
            .insert(object.location.clone(), object);
    }
    Ok(result)
}

pub async fn run(store: &dyn ObjectStore, inventory: Inventory) -> Result<()> {
    let mut roots = Roots::default();
    for file in inventory.roots.iter().chain(&inventory.retain) {
        let before = inventory.roots.contains(file).then_some(inventory.before);
        roots
            .add(&fs::read_to_string(file)?, inventory.system_id, before)
            .with_context(|| format!("reading {}", file.display()))?;
    }
    ensure!(
        !roots.exported.is_empty() && roots.exported == roots.databases,
        "missing one or more database inventories"
    );
    let first = candidates(store, &roots, inventory.before).await?;
    let second = candidates(store, &roots, inventory.before).await?;
    ensure!(first == second, "object inventory changed during the scan");
    eprintln!(
        "Dry run only. {} candidate generations. Verify backup, PITR and replica retention independently.",
        first.len()
    );
    for object in first.into_values().flat_map(BTreeMap::into_values) {
        println!("{}", object.location);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fail_closed_on_incomplete_exports() {
        let header = "PDB1 123 1 100 1,2";
        let inventory = format!("{header}\n123abcde\nEND 1\n");
        let mut roots = Roots::default();
        roots.add(&inventory, 123, Some(99)).unwrap();
        assert_ne!(roots.databases, roots.exported);
        assert!(roots.prefixes.contains("123abcde"));
        assert!(roots.add(&inventory, 456, None).is_err());
        assert!(roots.add(&format!("{header}\nEND 1"), 123, None).is_err());
        assert!(
            roots
                .add(&format!("{header}\n123abcde"), 123, None)
                .is_err()
        );
        assert!(
            roots
                .add("PDB1 123 2 50 1,2\nEND 0", 123, Some(99))
                .is_err()
        );
        roots
            .add("PDB1 123 2 110 1,2\nEND 0", 123, Some(99))
            .unwrap();
        assert_eq!(roots.databases, roots.exported);
    }

    #[test]
    fn only_known_chunks_are_candidates() {
        assert!(managed_chunk("ctid_map.0"));
        assert!(managed_chunk("fast.120"));
        for other in ["bin.1", "del.12", "idx.-1", "idx.01", "term.4/b", "idx.0.1"] {
            assert!(!managed_chunk(other));
        }
    }
}
