use super::*;

#[test]
fn vm_cloud_init_token_is_redacted_on_create_and_retained_destroy_input(
) -> Result<(), Box<dyn std::error::Error>> {
    let forgejo = "vm-secret-\"quoted\"-canary";
    let gitlab = "glrt-vm-secret-canary";
    let material = shaula_core::ports::gitlab::GitlabBootstrapMaterial::new(
        "https://gitlab.test",
        7,
        "runner",
        shaula_core::secret::SecretString::new(gitlab),
    )?;
    let vm = shaula_core::template::GitlabVmBootstrap::from_registration(&material);
    // Create passes the envelope; Destroy reloads the protected tfvars document.
    for (token, input) in [
        (forgejo, serde_json::json!({"forgejo_vm":{"token":forgejo}})),
        (gitlab, serde_json::json!({ "gitlab_vm": vm })),
    ] {
        for input in [input.clone(), serde_json::json!({ "shaula": input })] {
            let values = SensitiveValues::from_input(&input, &[]);
            let mut sanitizer = Sanitizer::new(std::sync::Arc::new(values));
            for secret in [
                token.into(),
                STANDARD.encode(token),
                hex::encode(token),
                serde_json::to_string(token)?.trim_matches('"').to_string(),
            ] {
                let record = format!("Error: provider echoed {secret}\n");
                let output = sanitizer.feed(record.as_bytes());
                assert_eq!(output[0].0, "Error: provider echoed [REDACTED]\n");
            }
        }
    }
    Ok(())
}

// molecule's Proxmox profile: numeric sizing, the HTTP backend's fixed
// retry/method settings and GitHub JIT `.runner` fields (`"PoolId":"1"`,
// `"Ephemeral":"True"`) made every `1`/`2`/`5`/`true` in plan output,
// provider versions, resource IDs and ISO digests read `[REDACTED]`.
#[test]
fn numeric_inputs_and_public_backend_settings_are_not_redacted() {
    let token = "root@pam!shaula=0b9c2a1e-canary";
    let runner = r#"{"PoolId":"1","RunnerScaleSetId":"1","Ephemeral":"True","UseV2Flow":"true","AgentName":"runner-canary"}"#;
    let jit = serde_json::json!({
        ".runner": STANDARD.encode(runner),
        ".credentials_rsaparams": STANDARD.encode(r#"{"d":"jit-canary"}"#),
    });
    let input = serde_json::json!({"shaula": {
        "bindings": {"proxmox_token": token, "proxmox_vmid_begin": 9000},
        "parameters": {"cpu_cores": 2, "memory_mb": 4096, "threads": "8", "zone": "zone"},
        "jit_config": STANDARD.encode(jit.to_string()),
    }});
    let address = "http://127.0.0.1:9/state/address-canary";
    let mut env: Vec<(String, String)> = [
        ("TF_HTTP_ADDRESS", address),
        ("TF_HTTP_LOCK_ADDRESS", address),
        ("TF_HTTP_UNLOCK_ADDRESS", address),
        ("TF_HTTP_UPDATE_METHOD", "POST"),
        ("TF_HTTP_LOCK_METHOD", "LOCK"),
        ("TF_HTTP_UNLOCK_METHOD", "UNLOCK"),
        ("TF_HTTP_USERNAME", "shaula-state"),
        ("TF_HTTP_PASSWORD", "password-canary"),
        ("TF_HTTP_RETRY_MAX", "2"),
        ("TF_HTTP_RETRY_WAIT_MIN", "1"),
        ("TF_HTTP_RETRY_WAIT_MAX", "5"),
    ]
    .map(|(name, value)| (name.to_string(), value.to_string()))
    .into();
    // A provider-supplied variable is not a public setting even when tiny.
    env.push(("PROVIDER_PIN".into(), "pin-canary".into()));
    let mut sanitizer = Sanitizer::new(std::sync::Arc::new(SensitiveValues::from_input(
        &input, &env,
    )));
    for line in [
        "proxmox_qemu_vm.runner: Creation complete after 2s [id=tyo-01-generic/qemu/9001]\n",
        "Plan: 0 to add, 0 to change, 2 to destroy.\n",
        "- Installed indexyz/proxmox v0.5.1 (self-signed, key ID BC71377E49D4FF7E)\n",
        "Releasing state lock (POST/LOCK/UNLOCK as shaula-state). This may take a few moments...\n",
        "      + enabled = true\n",
        "      ~ ephemeral = False -> True (threads 8)\n",
    ] {
        assert_eq!(sanitizer.feed(line.as_bytes())[0].0, line);
    }
    for secret in [
        token.to_string(),
        STANDARD.encode(token),
        hex::encode(token),
        "jit-canary".into(),
        "runner-canary".into(),
        "zone".into(),
        "password-canary".into(),
        address.into(),
        "pin-canary".into(),
    ] {
        let output = sanitizer.feed(format!("Error: echoed {secret}\n").as_bytes());
        assert!(output[0].0.contains("[REDACTED]"), "{secret}");
        assert!(!output[0].0.contains("canary"), "{secret}");
    }
}

#[test]
fn split_secret_and_unsafe_provider_dump_are_never_released() {
    let values = SensitiveValues::from_input(&serde_json::json!({"jit_config":"abcdef"}), &[]);
    let mut sanitizer = Sanitizer::new(std::sync::Arc::new(values));
    assert!(sanitizer.feed(b"Error: abc").is_empty());
    let text = sanitizer
        .feed(b"def\n")
        .into_iter()
        .map(|v| v.0)
        .collect::<String>();
    assert!(!text.contains("abc"));
    assert!(!text.contains("def"));
    assert!(text.contains("Error:"));
    assert_eq!(
        sanitizer.feed(b"password = arbitrary-new-secret\n")[0].0,
        "password = [REDACTED]\n"
    );
}

#[test]
fn truncated_record_is_withheld_and_detailed_progress_survives() {
    let mut sanitizer = Sanitizer::new(std::sync::Arc::new(SensitiveValues::default()));
    sanitizer.feed(b"Error: half-secret");
    assert_eq!(sanitizer.finish(false).map(|v| v.0), Some(WITHHELD.into()));
    let line =
        sanitizer.feed(b"docker_container.runner: Creation complete after 5s [id=private-id]\n");
    assert_eq!(
        line[0].0,
        "docker_container.runner: Creation complete after 5s [id=private-id]\n"
    );
    assert_eq!(
        sanitizer.feed(b"Apply complete! Resources: 1 added, 0 changed, 0 destroyed.\n")[0].0,
        "Apply complete! Resources: 1 added, 0 changed, 0 destroyed.\n"
    );
}

#[test]
fn exhausted_budget_withholds_and_known_values_are_redacted_in_place() {
    let input = serde_json::json!({"bindings": {"large": "x".repeat(RECORD_LIMIT + 1)}});
    let mut sanitizer = Sanitizer::new(std::sync::Arc::new(SensitiveValues::from_input(
        &input,
        &[],
    )));
    assert_eq!(
        sanitizer.feed(b"Apply complete! Resources: 1 added, 0 changed, 0 destroyed.\n")[0].0,
        WITHHELD
    );
    let mut sanitizer = Sanitizer::new(std::sync::Arc::new(SensitiveValues::from_input(
        &serde_json::Value::Null,
        &[("TF_HTTP_PASSWORD".into(), "private.backend".into())],
    )));
    assert_eq!(
        sanitizer.feed(b"private.backend: Creating...\n")[0].0,
        "[REDACTED]: Creating...\n"
    );
}
