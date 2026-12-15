# GeWu Experts

An Expert packages domain instructions, custom skills and custom tools as one
versioned release. Install its dependencies together, then select it in the
regular Agent picker or reference it in a Workflow.

## Install and select

On a configured GeWu host with a trusted Expert market:

```sh
gewu expert browse --query dataset
gewu expert install gewu/dataset-explorer@0.1.1
gewu expert list
```

The GUI's **Experts** tab uses the same installer. Installation refreshes the
Agent picker; choose the installed version there. Installing a release leaves
the current conversation's selection unchanged. **Use now** is a shortcut.

The public Beta market requires `experts.default_market: true` in the host
configuration. Explicit `experts.markets` replace it. Listing agents stays local
and works while the market is offline. A cached, verified installation can be
reused offline.

## Author a package

```yaml
schema_version: 3
id: example/domain
version: 1.0.0
description: Help with a specific class of domain questions.
base: agent
native_tools: baseline-v1
instructions: Use the methods skill and the packaged reader when relevant.
skills:
  methods: {path: ./skills/methods}
tools:
  reader: {path: ./tools/reader}
```

Local paths resolve relative to this YAML. A skill directory contains `SKILL.md`
and its helpers; a tool directory contains `tool.yaml` and its executables.
Dependencies may instead use exact published references. Preparation resolves
and locks their contents; updating a dependency is deliberate.

```sh
gewu expert ensure --source expert.yaml
gewu expert export --source expert.yaml --state-dir .expert-build
```

`ensure --source` reads server-side files. `export` reads client-local files for
publication. Legacy package manifests v1 and v2 remain readable. Instructions-only
Experts are supported; custom skills and tools are optional.

## Use in a Workflow

Use the installed reference returned by the host:

```yaml
schema_version: 4
name: domain-investigation
nodes:
  - id: investigate
    expert: prepared:THE_RETURNED_CONTENT_DIGEST
    with:
      prompt: Investigate the requested question.
      environment: {binding: analysis}
    outputs:
      answer: {type: text}
```

Expert nodes use the existing native Agent and Workflow execution paths. Existing
Workflow YAML and builtin agents retain their behavior.

## Host setup and boundaries

Packaged native CLI execution currently needs a supported Linux host, Bubblewrap
and a host-owned runtime binding. Configure the runtime and model once; users do
not register each packaged executable or copy skills manually. The host reports a
missing runtime or unsupported tool interface explicitly. Installation is not
proof that every dataset or model is available.

The host grants filesystem, network and data access. An Expert cannot grant
itself a private dataset. Dataset declarations support domain packages that need
them; other Experts need no data catalog configuration.

Signatures, package hashes and dependency pins protect installation integrity.
Version selection persists with the conversation and saved Workflow. Evidence
reports or download receipts are instructions/skills of the particular Expert,
not a requirement for every Expert. For example, dataset-explorer retrieves
public files when requested and records its download receipt.
