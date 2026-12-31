//! Group only explicitly selected files. For a just-extracted layer, send
//! positions in the verified manifest instead of a second copy of all paths.
use smartzip_sdk::{Group, OutputGroup};
use std::{collections::HashMap, io, path::PathBuf};

pub(super) fn selected(inputs: &[PathBuf]) -> io::Result<Vec<Group>> {
    let selected = smartzip_engine::root_inputs::group_selected_inputs(inputs)?;
    Ok(selected
        .into_iter()
        .map(|mut group| {
            let (inputs, category) = match group.candidates.len() {
                0 => {
                    let category =
                        smartzip_archive::session::OpenOptions::authorized(group.members.clone())
                            .err()
                            .map(|error| error.category().to_owned());
                    (group.members, category)
                }
                1 if group.candidates[0].len() == group.members.len() => {
                    (group.candidates.pop().unwrap(), None)
                }
                _ => (group.members, Some("ambiguous_volumes".into())),
            };
            Group { inputs, category }
        })
        .collect())
}

pub(super) fn outputs(
    result: &smartzip_engine::ExtractWorkflowResult,
) -> io::Result<Vec<OutputGroup>> {
    let paths = result
        .archive_results
        .iter()
        .flat_map(|archive| archive.manifest.iter().flatten())
        .filter(|member| member.status == "written")
        .map(|member| {
            member
                .output
                .clone()
                .filter(|_| member.deliver && member.present)
                .ok_or_else(|| io::Error::other("expected a complete single layer"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let indices: HashMap<_, _> = paths
        .iter()
        .enumerate()
        .map(|(i, path)| (path, i))
        .collect();
    selected(&paths)?
        .into_iter()
        .map(|group| {
            let members = group
                .inputs
                .iter()
                .map(|path| {
                    indices
                        .get(path)
                        .copied()
                        .ok_or_else(|| io::Error::other("unknown volume outside manifest"))
                })
                .collect::<io::Result<Vec<_>>>()?;
            Ok(OutputGroup {
                members,
                category: group.category,
            })
        })
        .collect()
}
