#![cfg(target_os = "linux")]

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use gewu_core::{
    traits::{LlmProvider, Tool},
    types::{Message, ProviderEvent},
};
use gewu_server::{
    registry::ModelCatalog,
    workflows::{WorkflowHost, WorkflowService, resources::ResourceRegistry},
};
use serde_json::Value;
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};
use std::{
    error::Error,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

fn registry(root: &std::path::Path) -> ResourceRegistry {
    serde_json::from_value(json!({
        "resources":{"genome":{"path":root.join("genome.txt"),"manifest":root.join("resource.json"),"revision":"v1","kind":"fixture"}},
        "environments":{"fixture":{
            "runtime_roots":["/usr","/bin","/lib","/lib64"],
            "runtime_manifest":root.join("runtime.json"),"resources":["genome"],"network":false
        }}
    })).unwrap()
}

async fn fixture(root: &std::path::Path) -> Arc<WorkflowService> {
    fixture_with_registry(root, registry(root)).await
}

async fn fixture_with_registry(
    root: &std::path::Path,
    resources: ResourceRegistry,
) -> Arc<WorkflowService> {
    std::fs::write(root.join("genome.txt"), "ACGT\n").unwrap();
    std::fs::write(root.join("resource.json"), "{\"assembly\":\"fixture\"}").unwrap();
    std::fs::write(root.join("runtime.json"), "{\"revision\":\"test-runtime\"}").unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            entries: Arc::new(BTreeMap::new()),
            default: "unused".into(),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(resources);
    WorkflowService::new(pool, root.join("runs"), Arc::new(host))
        .await
        .unwrap()
}

#[tokio::test]
async fn online_v2_runtime_has_dns_and_trust_without_host_files_or_credentials() {
    let root = tempfile::tempdir().unwrap();
    let mut value = serde_json::to_value(registry(root.path())).unwrap();
    value["environments"]["fixture"]["schema_version"] = json!(2);
    value["environments"]["fixture"]
        .as_object_mut()
        .unwrap()
        .remove("network");
    let resources: ResourceRegistry = serde_json::from_value(value).unwrap();
    let service = fixture_with_registry(root.path(), resources).await;
    let outside = root.path().join("outside-secret");
    std::fs::write(&outside, "not granted").unwrap();
    std::fs::write(
        root.path().join("probe.py"),
        format!(
            "import json,os,ssl\n\
         assert open('/etc/resolv.conf').read().strip()\n\
         assert ssl.create_default_context().cert_store_stats()['x509_ca'] > 0\n\
         assert not os.path.exists({outside:?})\n\
         assert not os.path.exists('/etc/shadow')\n\
         assert not any(k.endswith(('API_KEY','TOKEN','PASSWORD')) for k in os.environ)\n\
         print(json.dumps({{'online_runtime':True}}))\n"
        ),
    )
    .unwrap();
    let run = service
        .submit("owner", root.path(), "online-runtime", SOURCE)
        .await
        .unwrap();
    let result = service.wait("owner", &run.run_id).await.unwrap();
    assert_eq!(result.status, "succeeded", "{:?}", result.error);
    assert_eq!(
        result.outputs["probe"]["result"],
        json!({"online_runtime":true})
    );
}

const SOURCE: &str = "schema_version: 1\nname: bound\nnodes:\n - id: probe\n   uses: '@evaluation@1'\n   with: {interpreter: /usr/bin/python3, script: probe.py, environment: {binding: fixture, resources: [genome]}}\n   outputs: {result: {type: json}}\n";

#[tokio::test]
async fn checked_package_freezes_grants_and_rejects_changed_or_old_authority() {
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    std::fs::write(root.path().join("probe.py"), "print('{}')").unwrap();
    let package = service.check(SOURCE, root.path()).unwrap();
    let saved = package.plan.nodes[0].config["environment"].clone();
    assert_eq!(
        saved["filesystem"]["schema_version"], 1,
        "filesystem layout was not frozen"
    );
    let grants = saved["filesystem"]["grants"].as_array().unwrap();
    assert!(grants.iter().any(|g| g["target"]
        == json!({"kind":"attempt","path":"resources/genome"})
        && g["access"] == "read"));
    let mut tampered = saved.clone();
    tampered["filesystem"]["grants"][0]["access"] = json!("read");
    assert!(
        registry(root.path())
            .verify(&serde_json::from_value(tampered).unwrap())
            .is_err()
    );
    let mut old = saved;
    old.as_object_mut().unwrap().remove("filesystem");
    assert!(
        serde_json::from_value::<gewu_server::workflows::resources::ResolvedEnvironment>(old)
            .is_err(),
        "old authority was silently recomputed from current settings"
    );
}

#[tokio::test]
async fn scoped_agent_cannot_use_the_native_workflow_tool_as_an_unscoped_delegate() {
    use gewu_core::{
        filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope},
        types::ToolContext,
    };
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    let ctx = ToolContext::new("parent", "workflow")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![PathGrant {
                source: root.path().into(),
                target: root.path().into(),
                access: PathAccess::ReadWrite,
                scope: PathScope::DirectoryTree,
            }])
            .unwrap(),
        ));
    let tool = gewu_server::workflows::WorkflowTool {
        service,
        workspace: root.path().into(),
    };
    assert!(
        tool.execute(json!({"action":"describe"}), &ctx)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_bound_validation_request_cannot_be_ignored_on_a_local_producer() {
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    std::fs::write(root.path().join("probe.py"), "print('{}')").unwrap();
    let source=SOURCE.replace(", environment: {binding: fixture, resources: [genome]}","")
        .replace("   outputs:","   validation: {interpreter: /usr/bin/python3, script: probe.py, environment: {binding: fixture, resources: [genome]}}\n   outputs:");
    assert!(
        service.check(&source, root.path()).is_err(),
        "bound validator request was silently executed in a local environment"
    );
}

#[tokio::test]
async fn bound_evaluator_reads_resource_but_cannot_write_it_or_inherit_credentials() {
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    std::fs::write(root.path().join("outside-secret"), "not mounted").unwrap();
    std::fs::write(
        root.path().join("probe.py"),
        format!(
            r#"import json,os
assert open('resources/genome').read() == 'ACGT\n'
try:
    open('resources/genome','w').write('bad')
except OSError:
    pass
else:
    raise AssertionError('resource was writable')
assert not os.path.exists({outside:?})
assert not any(k.endswith(('API_KEY','TOKEN','PASSWORD')) for k in os.environ)
open('output.txt','w').write('private output')
print(json.dumps({{'sequence':'ACGT','read_only':True}}))
"#,
            outside = root.path().join("outside-secret").to_str().unwrap()
        ),
    )
    .unwrap();
    service.check(SOURCE, root.path()).unwrap();
    assert!(!root.path().join("runs").exists());
    let run = service
        .submit("owner", root.path(), "bound-read", SOURCE)
        .await
        .unwrap();
    let result = service.wait("owner", &run.run_id).await.unwrap();
    assert_eq!(result.status, "succeeded", "{:?}", result.error);
    assert_eq!(
        result.outputs["probe"]["result"],
        json!({"sequence":"ACGT","read_only":true})
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("genome.txt")).unwrap(),
        "ACGT\n"
    );
}

#[tokio::test]
async fn resource_drift_and_ungranted_ids_are_rejected_before_execution() {
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    std::fs::write(root.path().join("probe.py"), "print('{}')").unwrap();
    let package = service.check(SOURCE, root.path()).unwrap();
    let saved =
        serde_json::from_value(package.plan.nodes[0].config["environment"].clone()).unwrap();
    let catalog = registry(root.path());
    catalog.verify(&saved).unwrap();
    std::fs::write(root.path().join("genome.txt"), "TGCA\n").unwrap();
    assert!(catalog.verify(&saved).is_err());
    assert!(
        service
            .check(&SOURCE.replace("[genome]", "[other]"), root.path())
            .is_err()
    );
    assert!(
        service
            .check(&SOURCE.replace("[genome]", "[genome, genome]"), root.path())
            .is_err()
    );
}

#[tokio::test]
async fn interpreter_outside_selected_runtime_is_a_check_error_not_a_late_exec_failure() {
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    std::fs::write(root.path().join("probe.py"), "print('{}')").unwrap();
    let interpreter = root.path().join("outside-python");
    std::fs::copy("/usr/bin/python3", &interpreter).unwrap();
    let source = SOURCE.replace("/usr/bin/python3", interpreter.to_str().unwrap());
    assert!(
        service.check(&source, root.path()).is_err(),
        "check accepted an interpreter unavailable inside the environment"
    );
}

struct Scripted {
    step: AtomicUsize,
    requests: Mutex<Vec<Value>>,
    mutate_on_finish: Mutex<Option<std::path::PathBuf>>,
}
#[async_trait]
impl LlmProvider for Scripted {
    fn build(
        &self,
        messages: &[Message],
        _: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(json!({"messages":messages}))
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        self.requests.lock().unwrap().push(request);
        let action = match self.step.fetch_add(1, Ordering::SeqCst) {
            0 => Some(("skill", json!({"name":"selected"}))),
            1 => Some(("read_file", json!({"file_path":"resources/genome"}))),
            2 => Some(("read_file", json!({"file_path":"runtime-lock.json"}))),
            3 => Some((
                "bash",
                json!({"workdir":"scratch","command":"test \"$(cat ../resources/genome)\" = ACGT; if printf bad > ../resources/genome 2>/dev/null; then exit 9; fi; if printf forged > ../.workflow-agent.json 2>/dev/null; then exit 10; fi; printf shell-evidence > evidence.txt"}),
            )),
            _ => None,
        };
        if action.is_none()
            && let Some(path) = self.mutate_on_finish.lock().unwrap().take()
        {
            std::fs::write(path, "TGCA\n").unwrap();
        }
        let events = if let Some((name, args)) = action {
            vec![
                ProviderEvent::ToolCallStart {
                    id: "call".into(),
                    name: name.into(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "call".into(),
                    delta: args.to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".into()),
                },
            ]
        } else {
            vec![
                ProviderEvent::ContentDelta {
                    delta: "done".into(),
                },
                ProviderEvent::Finish { reason: None },
            ]
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec!["fixture".into()])
    }
}

async fn agent_fixture(root: &std::path::Path) -> (Arc<WorkflowService>, Arc<Scripted>) {
    let _ = fixture(root).await;
    let provider = Arc::new(Scripted {
        step: AtomicUsize::new(0),
        requests: Mutex::new(vec![]),
        mutate_on_finish: Mutex::new(None),
    });
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let skill = root.join("selected");
    std::fs::create_dir(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "SKILL_BYTES_ACTUALLY_LOADED").unwrap();
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                gewu_server::bootstrap::ModelEntry {
                    provider: provider.clone(),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                    configuration_id: "fixture".into(),
                },
            )])),
        },
        vec![gewu_tools::SkillInfo {
            name: "selected".into(),
            description: Some("fixture method".into()),
            content: "SKILL_BYTES_ACTUALLY_LOADED".into(),
            location: skill.join("SKILL.md"),
        }],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(registry(root));
    (
        WorkflowService::new(pool, root.join("runs"), Arc::new(host))
            .await
            .unwrap(),
        provider,
    )
}

const AGENT: &str = "schema_version: 1\nname: bound-agent\nnodes:\n - id: research\n   uses: '@basic_agent@1'\n   with: {model: fixture, tools: [skill, read_file, bash], skills: [selected], prompt: inspect, environment: {binding: fixture, resources: [genome]}}\n   outputs: {evidence: {type: file, path: scratch/evidence.txt, min_bytes: 1}}\n";

#[tokio::test]
async fn bound_agent_really_loads_frozen_skill_reads_alias_and_runs_supervised_shell() {
    let root = tempfile::tempdir().unwrap();
    let (service, provider) = agent_fixture(root.path()).await;
    service.check(AGENT, root.path()).unwrap();
    assert_eq!(
        provider.step.load(Ordering::SeqCst),
        0,
        "check made a model call"
    );
    service
        .submit("owner", root.path(), "agent", AGENT)
        .await
        .unwrap();
    let result = service.wait("owner", "agent").await.unwrap();
    assert_eq!(result.status, "succeeded", "{:?}", result.error);
    let requests = provider
        .requests
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .to_string();
    assert!(requests.contains("SKILL_BYTES_ACTUALLY_LOADED"));
    assert!(requests.contains("ACGT"));
    assert!(
        requests.contains("test-runtime"),
        "agent could not read the exact selected runtime lock"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("genome.txt")).unwrap(),
        "ACGT\n"
    );
    let output=service.handle("owner",root.path(),serde_json::from_value(json!({"action":"read_output","run_id":"agent","node":"research","port":"evidence"})).unwrap()).await;
    assert_eq!(output["ok"], true, "{output}");
    assert_eq!(output["data"]["content_base64"], "c2hlbGwtZXZpZGVuY2U=");
}

#[tokio::test]
async fn offline_environment_cannot_bypass_network_policy_through_host_web_tools() {
    let root = tempfile::tempdir().unwrap();
    let (service, _) = agent_fixture(root.path()).await;
    let source = AGENT
        .replace("[skill, read_file, bash]", "[webfetch]")
        .replace("skills: [selected]", "skills: []");
    assert!(
        service.check(&source, root.path()).is_err(),
        "offline environment exposed a host-network tool"
    );
}

#[tokio::test]
async fn resource_changed_during_a_node_cannot_publish_accepted_evidence() {
    let root = tempfile::tempdir().unwrap();
    let (service, provider) = agent_fixture(root.path()).await;
    *provider.mutate_on_finish.lock().unwrap() = Some(root.path().join("genome.txt"));
    service
        .submit("owner", root.path(), "drift", AGENT)
        .await
        .unwrap();
    let result = service.wait("owner", "drift").await.unwrap();
    assert_eq!(
        result.status, "failed",
        "mutable data was accepted as the frozen resource revision"
    );
    assert!(result.error.unwrap().contains("RESOURCE_MISMATCH"));
    assert!(result.outputs.is_empty());
}

#[tokio::test]
async fn timed_out_bound_evaluator_drains_its_entire_namespace() {
    let root = tempfile::tempdir().unwrap();
    let service = fixture(root.path()).await;
    std::fs::write(
        root.path().join("probe.py"),
        "import time,subprocess\nsubprocess.Popen(['sleep','60'])\ntime.sleep(60)",
    )
    .unwrap();
    let source = SOURCE.replace(
        "   outputs:",
        "   policy: {attempt_timeout_ms: 300}\n   outputs:",
    );
    service
        .submit("owner", root.path(), "timeout", &source)
        .await
        .unwrap();
    let result = service.wait("owner", "timeout").await.unwrap();
    assert_eq!(result.status, "failed");
    assert!(result.error.unwrap().contains("TIMEOUT"));
    let prefix = root.path().to_string_lossy();
    for process in std::fs::read_dir("/proc").unwrap().flatten() {
        if let Ok(args) = std::fs::read(process.path().join("cmdline")) {
            assert!(
                !String::from_utf8_lossy(&args).contains(prefix.as_ref()),
                "bound evaluator process survived timeout"
            );
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RuntimeSmokeConfig {
    registry: ResourceRegistry,
    output_root: std::path::PathBuf,
    python: std::path::PathBuf,
    python_prefix: std::path::PathBuf,
    ucf: std::path::PathBuf,
    imports: Vec<String>,
    query: Vec<String>,
    expected_stdout_sha256: String,
}

#[tokio::test]
#[ignore = "Requires GEWU_NATIVE_ENV_TEST=1 and an explicit credential-free GEWU_NATIVE_RUNTIME_CONFIG; never uses live services"]
async fn pinned_ucf_and_py311_execute_in_a_native_bound_attempt() {
    use base64::Engine as _;
    assert_eq!(std::env::var("GEWU_NATIVE_ENV_TEST").as_deref(), Ok("1"));
    let path =
        std::env::var("GEWU_NATIVE_RUNTIME_CONFIG").expect("explicit runtime fixture required");
    let config: RuntimeSmokeConfig = serde_json::from_slice(
        &gewu_tools::workflow::evaluation::read_bounded(std::path::Path::new(&path), 1024 * 1024)
            .unwrap(),
    )
    .unwrap();
    std::fs::create_dir(&config.output_root)
        .expect("engineering fixture outputs must be create-only");
    let probe = json!({"ucf":config.ucf,"python_prefix":config.python_prefix,"imports":config.imports,"query":config.query,"expected_sha256":config.expected_stdout_sha256});
    let script = format!(
        r#"import hashlib,importlib,json,os,subprocess,sys
c=json.loads({encoded})
assert sys.prefix == c['python_prefix'], (sys.prefix,c['python_prefix'])
versions={{name:str(getattr(importlib.import_module(name),'__version__','stdlib')) for name in c['imports']}}
result=subprocess.run([c['ucf']]+c['query'],capture_output=True,timeout=30,check=True)
assert 0 < len(result.stdout) <= 65536
digest=hashlib.sha256(result.stdout).hexdigest()
assert digest == c['expected_sha256'], 'bound UCF query differs from the captured host query'
# No truncation or write is attempted on real data, even if confinement regresses.
try:
 fd=os.open('resources/genome',os.O_WRONLY)
except OSError:
 pass
else:
 os.close(fd)
 raise AssertionError('resource allowed a writable open')
with open('query.txt','xb') as stream: stream.write(result.stdout)
print(json.dumps({{'prefix':sys.prefix,'imports':versions,'query_bytes':len(result.stdout),'query_sha256':digest,'read_only':True}}))
"#,
        encoded = serde_json::to_string(&probe.to_string()).unwrap()
    );
    std::fs::write(config.output_root.join("probe.py"), script).unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}?mode=rwc",
            config.output_root.join("native.sqlite").display()
        ))
        .await
        .unwrap();
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            entries: Arc::new(BTreeMap::new()),
            default: "no-model".into(),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(config.registry);
    let service = WorkflowService::new(pool, config.output_root.join("runs"), Arc::new(host))
        .await
        .unwrap();
    let source = json!({"schema_version":1,"name":"pinned-runtime-smoke","nodes":[{"id":"probe","uses":"@evaluation@1","with":{"interpreter":config.python,"script":"probe.py","environment":{"binding":"native-smoke","resources":["genome"]}},"outputs":{"result":{"type":"json"},"evidence":{"type":"file","path":"query.txt","min_bytes":1}},"policy":{"attempt_timeout_ms":600000}}]}).to_string();
    let package = service.check(&source, &config.output_root).unwrap();
    assert!(
        !config.output_root.join("runs").exists(),
        "check executed the probe"
    );
    service
        .submit(
            "engineering",
            &config.output_root,
            "pinned-native-runtime",
            &source,
        )
        .await
        .unwrap();
    let result = service
        .wait("engineering", "pinned-native-runtime")
        .await
        .unwrap();
    assert_eq!(result.status, "succeeded", "{:?}", result.error);
    assert_eq!(
        result.outputs["probe"]["result"]["query_sha256"],
        config.expected_stdout_sha256
    );
    let artifact = service.handle("engineering", &config.output_root, serde_json::from_value(json!({"action":"read_output","run_id":"pinned-native-runtime","node":"probe","port":"evidence"})).unwrap()).await;
    assert_eq!(artifact["ok"], true, "{artifact}");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(artifact["data"]["content_base64"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        gewu_tools::workflow::evaluation::sha256(&bytes),
        config.expected_stdout_sha256
    );
    use std::io::Write;
    std::fs::OpenOptions::new().write(true).create_new(true).open(config.output_root.join("receipt.json")).unwrap().write_all(&serde_json::to_vec_pretty(&json!({"schema":"native-runtime-smoke/1","package_digest":package.digest,"run":result,"accepted_artifact":artifact,"model_calls":0,"scientific_acceptance":false,"not_checked":["bulk payload checksums","other locus methods","research client/UI"]})).unwrap()).unwrap();
}
