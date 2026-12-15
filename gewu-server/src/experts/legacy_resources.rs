/// Capability ids a native projection can serve with the readers shipped today.
/// Unknown native kinds get none, so a `requires` declaration fails closed.
pub(super) fn native_capabilities(kind: &str, format: Option<&str>) -> Vec<&'static str> {
    match (kind, format) {
        ("dataset_project", Some("tachyon-data-project")) => vec!["dataset.discover"],
        ("genome_reference", Some("ucf")) => vec!["reference.sequence"],
        ("genomic_annotation", Some("ucf")) => vec!["reference.intervals"],
        ("comparative_alignment", Some("ucf")) => vec!["reference.alignment"],
        ("sc_rna", Some("ucf")) => vec!["rna.alignments"],
        ("cell_events", Some("ucf")) => vec!["atac.events"],
        _ => vec![],
    }
}

/// One verified reader invocation for a capability. The command is the exact
/// form accepted by the pinned executable; `{path}` is the mounted leaf.
pub(super) struct ReaderTemplate {
    pub(super) capability: &'static str,
    pub(super) format: &'static str,
    pub(super) tool: &'static str,
    pub(super) coordinates: &'static str,
    pub(super) commands: &'static [&'static str],
}

/// Host-known readers. A capability without a row here stays unresolved, so the
/// descriptor can never promise a read that this host cannot perform.
const READERS: &[ReaderTemplate] = &[
    ReaderTemplate {
        capability: "dataset.discover",
        format: "tachyon-data-project",
        tool: "tachyon-data",
        coordinates: "0-based half-open",
        commands: &[
            "tachyon-data describe {path} --view agent --runtime-contract .gewu-profile/expert-tools.json --json",
        ],
    },
    ReaderTemplate {
        capability: "reference.intervals",
        format: "ucf",
        tool: "ucf-cli",
        coordinates: "0-based half-open",
        commands: &[
            "ucf-cli query gene-info --file {path} --symbol NAME",
            "ucf-cli query gene-info --file {path} --chrom CHR --start N --end N",
            "ucf-cli query gene-info --file {path} --batch-gene-ids ID1,ID2",
        ],
    },
    ReaderTemplate {
        capability: "reference.sequence",
        format: "ucf",
        tool: "ucf-cli",
        coordinates: "0-based half-open",
        commands: &[
            "ucf-cli query genome-reference --file {path} --list",
            "ucf-cli query genome-reference --file {path} --chrom CHR --start N --end N",
        ],
    },
    ReaderTemplate {
        capability: "reference.alignment",
        format: "ucf",
        tool: "ucf-cli",
        coordinates: "0-based half-open",
        commands: &[
            "ucf-cli query comparative-alignment --file {path} --species",
            "ucf-cli query comparative-alignment --file {path} --chrom CHR --start N --end N --presence",
        ],
    },
    ReaderTemplate {
        capability: "rna.alignments",
        format: "ucf",
        tool: "tachyon-splice",
        coordinates: "0-based half-open",
        commands: &[
            "tachyon-splice rna-chain-query --input {path} --regions regions.bed --output-dir chains-out",
        ],
    },
    ReaderTemplate {
        capability: "atac.events",
        format: "ucf",
        tool: "ucf-cli",
        coordinates: "0-based half-open",
        commands: &[
            "ucf-cli query sc-atac --file {path} --chrom-id N --start N --end N",
            "ucf-cli query sc-atac --file {path} --chrom-id N --start N --end N --cell-ids CELL1,CELL2",
        ],
    },
];

pub(super) fn reader_for(
    capability: &str,
    format: Option<&str>,
) -> Option<&'static ReaderTemplate> {
    READERS.iter().find(|reader| {
        reader.capability == capability && format.is_some_and(|format| format == reader.format)
    })
}
