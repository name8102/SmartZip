#![cfg(all(unix, feature = "client"))]
use smartzip_sdk::client::{
    Client, Decision, Extraction, Layout, Limits, Selection, ServiceFailure, Target, Traversal,
};
use std::{fs, path::Path, process::Command};

fn pack(dir: &Path, source: &str, output: &str) -> anyhow::Result<()> {
    let status = Command::new(std::env::var_os("SMARTZIP").unwrap())
        .current_dir(dir)
        .args([
            "--no-config",
            "--stateless",
            "a",
            source,
            "-f",
            "zip",
            "-o",
            output,
        ])
        .status()?;
    assert!(status.success());
    Ok(())
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn deliver_every_payload_of_one_carrier() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let carrier = dir.join("carrier.bin");
    let mut bytes = b"MZ synthetic carrier".to_vec();
    let mut inner = Vec::new();
    for name in ["first", "second"] {
        let folder = dir.join(name);
        fs::create_dir(&folder)?;
        fs::write(folder.join("page.txt"), name)?;
        pack(&folder, "page.txt", "inner.zip")?;
        pack(&folder, "inner.zip", "outer.zip")?;
        inner.push(fs::read(folder.join("inner.zip"))?);
        bytes.extend(fs::read(folder.join("outer.zip"))?);
        bytes.extend(b"padding");
    }
    fs::write(&carrier, bytes)?;
    let client = Client::new(dir.join("state"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let groups = client.groups(std::slice::from_ref(&carrier)).await?;
            let found = client.discover(&groups[0]).await?;
            assert_eq!(found.payloads.len(), 2);
            for scope in [
                smartzip_sdk::probe::Detection::Auto,
                smartzip_sdk::probe::Detection::Deep,
            ] {
                let largest = client
                    .clone()
                    .with_detection(scope)
                    .with_hit_actions(Some(smartzip_sdk::HitAction::Largest), None);
                let one = largest
                    .extract(&groups[0], &dir, None, Extraction::default())
                    .await?;
                assert_eq!(one.files.len(), 1);
                let selected = found
                    .payloads
                    .iter()
                    .enumerate()
                    .max_by_key(|(i, p)| (p.size, std::cmp::Reverse(*i)))
                    .unwrap()
                    .0;
                assert_eq!(fs::read(&one.files[0].0)?, inner[selected]);
            }
            let mut chosen = found.payloads[1].clone();
            let one = client
                .extract(
                    &groups[0],
                    &dir,
                    None,
                    Extraction {
                        target: Target::Payload(&chosen),
                        ..Default::default()
                    },
                )
                .await?;
            assert_eq!(fs::read(&one.files[0].0)?, inner[1]);
            drop(one);
            chosen.offset += 1;
            let mismatch = client
                .extract(
                    &groups[0],
                    &dir,
                    None,
                    Extraction {
                        target: Target::Payload(&chosen),
                        ..Default::default()
                    },
                )
                .await
                .err()
                .unwrap();
            assert!(mismatch.to_string().contains("内嵌归档与选区不一致"));
            let selected = client
                .catalog(&groups[0], Some(&found.payloads[1]), None)
                .await?;
            assert_eq!(selected.entries()[0].native.reference.index, 0);
            let pick = Extraction {
                target: Target::Members {
                    catalog: &selected,
                    indices: &[0],
                },
                traversal: Traversal::Recursive,
                layout: Layout::Smart,
                ..Default::default()
            };
            let one = client.extract(&groups[0], &dir, None, pick).await?;
            assert_eq!(one.files.len(), 1);
            assert_eq!(fs::read_to_string(&one.files[0].0)?, "second");
            drop(one);
            for mode in [
                Extraction::default(),
                Extraction {
                    traversal: Traversal::Recursive,
                    layout: Layout::Smart,
                    ..Default::default()
                },
            ] {
                let delivery = client.extract(&groups[0], &dir, None, mode).await?;
                assert_eq!(delivery.root, delivery.directory());
                assert_eq!(delivery.files.len(), 2);
                let mut files = delivery.files.clone();
                files.sort();
                for (n, (path, _)) in files.iter().enumerate() {
                    let root = delivery.root.join(format!("carrier-{}", n + 1));
                    assert!(path.starts_with(&root));
                    match mode.traversal {
                        Traversal::Layer => {
                            assert_eq!(*path, root.join("inner.zip"));
                            assert_eq!(fs::read(path)?, inner[n]);
                        }
                        Traversal::Recursive => {
                            assert_eq!(fs::read_to_string(path)?, ["first", "second"][n]);
                        }
                    }
                }
            }
            let stage = dir.join("staging");
            fs::create_dir(&stage)?;
            let limited = client.clone().with_limits(Limits {
                bytes: Some(inner.iter().map(|bytes| bytes.len() as u64).sum::<u64>() + 5),
                ..Default::default()
            });
            let result = limited
                .expand(
                    Selection::Identified(&groups[0]),
                    &stage,
                    None,
                    async { Ok(None) },
                    |_| Ok(Decision::Probe),
                )
                .await;
            assert!(
                result.is_err(),
                "the budget may not restart at layer boundaries"
            );
            assert_eq!(fs::read_dir(&stage)?.count(), 0);
            let expanded = client
                .expand(
                    Selection::Identified(&groups[0]),
                    &stage,
                    None,
                    async { Ok(None) },
                    |layer| {
                        if layer.depth == 1 {
                            assert_eq!(layer.siblings.len(), 2);
                            return Ok(
                                if layer.group.paths()[0]
                                    .starts_with(layer.siblings[0].paths()[0].parent().unwrap())
                                {
                                    Decision::OpenAndKeep
                                } else {
                                    Decision::Keep
                                },
                            );
                        }
                        Ok(Decision::Probe)
                    },
                )
                .await?;
            assert_eq!(expanded.files.len(), 3);
            assert!(expanded.files.iter().all(|file| *file.sources == [0]));
            assert_eq!(fs::read(&expanded.files[0].path)?, inner[0]);
            assert_eq!(fs::read(&expanded.files[1].path)?, inner[1]);
            assert_eq!(fs::read_to_string(&expanded.files[2].path)?, "first");
            drop(expanded);
            assert_eq!(fs::read_dir(&stage)?.count(), 0);
            fs::write(&carrier, &inner[0])?;
            let error = client
                .extract(&groups[0], &stage, None, pick)
                .await
                .err()
                .unwrap();
            assert_eq!(
                error.downcast_ref::<ServiceFailure>().unwrap().category,
                "stale_catalog"
            );
            assert_eq!(fs::read_dir(&stage)?.count(), 0);
            Ok(())
        })
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn incomplete_volume_is_not_a_loose_leaf() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let orphan = dir.join("game.7z.002");
    fs::write(&orphan, b"only the second volume")?;
    pack(&dir, "game.7z.002", "outer.zip")?;
    let client = Client::new(dir.join("state"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            for input in [orphan, dir.join("outer.zip")] {
                let wrapped = input.ends_with("outer.zip");
                let err = client
                    .expand(
                        Selection::Paths(&[input]),
                        &dir,
                        None,
                        async { Ok(None) },
                        |layer| {
                            Ok(if wrapped && layer.depth == 0 {
                                Decision::Open
                            } else {
                                Decision::Keep
                            })
                        },
                    )
                    .await
                    .err()
                    .unwrap();
                assert_eq!(
                    err.downcast_ref::<ServiceFailure>().unwrap().category,
                    "incomplete_volumes"
                );
            }
            Ok(())
        })
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn automatic_and_host_driven_depth_and_payload_limits_agree() -> anyhow::Result<()> {
    use smartzip_sdk::probe::Detection;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let stage = dir.join("stage");
    fs::create_dir(&stage)?;
    let mut carrier = b"MZ synthetic carrier".to_vec();
    for name in ["first", "second"] {
        fs::write(dir.join(name), name)?;
        let zip = format!("{name}.zip");
        pack(&dir, name, &zip)?;
        carrier.extend(fs::read(dir.join(zip))?);
        carrier.extend(b"padding");
    }
    fs::write(dir.join("carrier.bin"), &carrier)?;
    pack(&dir, "carrier.bin", "outer.zip")?;
    let client = Client::new(dir.join("state")).with_detection(Detection::Deep);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let groups = client.groups(&[dir.join("outer.zip")]).await?;
            for (depth, nested) in [(0, 0), (1, 1), (1, 2)] {
                let client = client.clone().with_limits(Limits {
                    depth,
                    nested,
                    ..Default::default()
                });
                let automatic = client
                    .extract(
                        &groups[0],
                        &stage,
                        None,
                        Extraction {
                            traversal: Traversal::Recursive,
                            ..Default::default()
                        },
                    )
                    .await
                    .map(|d| {
                        d.files
                            .iter()
                            .map(|(path, _)| fs::read(path).unwrap())
                            .collect::<Vec<_>>()
                    });
                let host = client
                    .expand(
                        Selection::Identified(&groups[0]),
                        &stage,
                        None,
                        async { Ok(None) },
                        |layer| {
                            assert_eq!(layer.depth, 1);
                            assert!(layer.depth <= depth);
                            Ok(Decision::Open)
                        },
                    )
                    .await
                    .map(|d| {
                        d.files
                            .iter()
                            .map(|f| fs::read(&f.path).unwrap())
                            .collect::<Vec<_>>()
                    });
                for result in [automatic, host] {
                    if nested == 1 {
                        let error = result.unwrap_err();
                        assert_eq!(
                            error.downcast_ref::<ServiceFailure>().unwrap().category,
                            "resource_limit"
                        );
                    } else if depth == 0 {
                        assert_eq!(result?, [carrier.clone()]);
                    } else {
                        let mut files = result?;
                        files.sort();
                        assert_eq!(files, [b"first".to_vec(), b"second".to_vec()]);
                    }
                }
                assert_eq!(fs::read_dir(&stage)?.count(), 0);
            }
            Ok(())
        })
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn branching_selection_is_breadth_first_and_charged_as_one_tree() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let stage = dir.join("stage");
    fs::create_dir(&stage)?;
    let branches = dir.join("branches");
    fs::create_dir(&branches)?;
    for name in ["z", "a"] {
        fs::write(dir.join(name), name)?;
        let inner = format!("inner-{name}.zip");
        pack(&dir, name, &inner)?;
        pack(&dir, &inner, &format!("branches/{name}.zip"))?;
    }
    pack(&dir, "branches", "outer.zip")?;
    let client = Client::new(dir.join("state"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let groups = client.groups(&[dir.join("outer.zip")]).await?;
            for (depth, nested) in [(1, 2), (2, 3), (2, 4)] {
                let client = client.clone().with_limits(Limits {
                    depth,
                    nested,
                    ..Default::default()
                });
                let fixed = client
                    .extract(
                        &groups[0],
                        &stage,
                        None,
                        Extraction {
                            traversal: Traversal::Recursive,
                            ..Default::default()
                        },
                    )
                    .await;
                let mut visited = vec![];
                let host = client
                    .expand(
                        Selection::Identified(&groups[0]),
                        &stage,
                        None,
                        async { Ok(None) },
                        |layer| {
                            visited.push(
                                layer.group.paths()[0]
                                    .file_name()
                                    .unwrap()
                                    .to_str()
                                    .unwrap()
                                    .to_owned(),
                            );
                            Ok(Decision::Open)
                        },
                    )
                    .await;
                assert_eq!(
                    visited,
                    ["a.zip", "z.zip", "inner-a.zip", "inner-z.zip"][..2 * depth]
                );
                if nested == 3 {
                    for error in [fixed.err().unwrap(), host.err().unwrap()] {
                        assert_eq!(
                            error.downcast_ref::<ServiceFailure>().unwrap().category,
                            "resource_limit"
                        );
                    }
                } else {
                    let host = host?;
                    assert!(host.files.iter().all(|f| *f.sources == [0]));
                    let mut actual = host
                        .files
                        .iter()
                        .map(|f| fs::read(&f.path))
                        .collect::<Result<Vec<_>, _>>()?;
                    let mut expected = fixed?
                        .files
                        .iter()
                        .map(|(p, _)| fs::read(p))
                        .collect::<Result<Vec<_>, _>>()?;
                    actual.sort();
                    expected.sort();
                    assert_eq!(actual, expected);
                    assert_eq!(actual.len(), 2);
                    if depth == 2 {
                        assert_eq!(actual, [b"a", b"z"]);
                    }
                }
                assert_eq!(fs::read_dir(&stage)?.count(), 0);
            }
            Ok(())
        })
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn peeling_releases_verified_staging_but_not_decoded_work() -> anyhow::Result<()> {
    use smartzip_sdk::client::{Boundary, Peel};
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let stage = dir.join("stage");
    fs::create_dir(&stage)?;
    fs::write(dir.join("leaf"), vec![0; 4096])?;
    pack(&dir, "leaf", "a.zip")?;
    pack(&dir, "a.zip", "b.zip")?;
    pack(&dir, "b.zip", "c.zip")?;
    let live = fs::metadata(dir.join("a.zip"))?.len() + 4096;
    assert!(fs::metadata(dir.join("b.zip"))?.len() < 4096);
    let inputs = [dir.join("c.zip")];
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            for (cap, total, success) in [
                (live - 1, None, false),
                (live, Some(live), false),
                (live, None, true),
            ] {
                let client = Client::new(dir.join("state"))
                    .with_stage_limit(cap)
                    .with_limits(Limits {
                        bytes: total,
                        ..Default::default()
                    });
                let result = client
                    .peel(
                        Peel {
                            inputs: &inputs,
                            parent: &stage,
                            boundary: Boundary::SingleChain,
                        },
                        None,
                        async { Ok(None) },
                        |layer| {
                            Ok(if layer.depth < 3 {
                                Decision::Open
                            } else {
                                Decision::Keep
                            })
                        },
                        |_| false,
                    )
                    .await;
                if success {
                    let delivery = result?.unwrap();
                    assert_eq!(fs::read(&delivery.files[0].0)?, vec![0; 4096]);
                } else {
                    let error = result.err().unwrap();
                    assert_eq!(
                        error.downcast_ref::<ServiceFailure>().unwrap().category,
                        "resource_limit"
                    );
                }
                assert_eq!(fs::read_dir(&stage)?.count(), 0);
            }
            Ok(())
        })
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn scan_extent_and_read_allowance_are_not_interchangeable() -> anyhow::Result<()> {
    use smartzip_sdk::probe::Detection;
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let stage = dir.join("stage");
    fs::create_dir(&stage)?;
    fs::write(dir.join("leaf"), b"payload")?;
    pack(&dir, "leaf", "a.zip")?;
    pack(&dir, "a.zip", "b.zip")?;
    let root = dir.join("b.zip");
    let size = fs::metadata(&root)?.len();
    let both = size + fs::metadata(dir.join("a.zip"))?.len();
    let client = Client::new(dir.join("state")).with_detection(Detection::Skip);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let groups = client.groups(&[root]).await?;
            let group = &groups[0];
            let coverage = client.discover(group).await?.coverage.unwrap();
            assert_eq!((coverage.input_bytes, coverage.extent_bytes), (size, size));
            assert!(coverage.read_bytes >= size);
            assert!(!coverage.finding_limit_reached);
            let error = client
                .clone()
                .with_scan_read_limit(coverage.read_bytes - 1)
                .discover(group)
                .await
                .err()
                .unwrap();
            assert_eq!(
                error.downcast_ref::<ServiceFailure>().unwrap().category,
                "resource_limit"
            );
            for limit in [both - 1, both] {
                let client = client
                    .clone()
                    .with_limits(Limits {
                        depth: 1,
                        ..Default::default()
                    })
                    .with_scan_read_limit(limit);
                let fixed = client
                    .extract(
                        group,
                        &stage,
                        None,
                        Extraction {
                            traversal: Traversal::Recursive,
                            ..Default::default()
                        },
                    )
                    .await;
                let host = client
                    .expand(
                        Selection::Identified(group),
                        &stage,
                        None,
                        async { Ok(None) },
                        |layer| {
                            Ok(if layer.depth == 1 {
                                Decision::Open
                            } else {
                                Decision::Keep
                            })
                        },
                    )
                    .await;
                if limit == both {
                    assert_eq!(fs::read(&fixed?.files[0].0)?, b"payload");
                    assert_eq!(fs::read(&host?.files[0].path)?, b"payload");
                } else {
                    for error in [fixed.err().unwrap(), host.err().unwrap()] {
                        assert_eq!(
                            error.downcast_ref::<ServiceFailure>().unwrap().category,
                            "resource_limit"
                        );
                    }
                }
                assert_eq!(fs::read_dir(&stage)?.count(), 0);
            }
            Ok(())
        })
}
