//! RS-01 acceptance tests: framing, config, mesh buffer codec and envelopes.

use ba_protocol::transport;
use ba_protocol::*;
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "ba-rs01-{tag}-{}-{}",
        std::process::id(),
        NEXT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn framing_roundtrip_eof_and_limits() {
    let (mut a, mut b) = transport::pair().unwrap();
    let req = Request::new("script.run", json!({"code": "return 1"}))
        .with_id("req-1")
        .with_token("secret");
    write_frame(&mut a, &req).unwrap();
    let got: Request = read_frame(&mut b).unwrap().expect("one frame");
    assert_eq!(got.id.as_deref(), Some("req-1"));
    assert_eq!(got.cmd, "script.run");
    assert_eq!(got.params["code"], "return 1");
    assert_eq!(got.token.as_deref(), Some("secret"));

    let resp = Response::ok(Some("req-1".into()), json!({"ok": true}), 1.23456);
    write_frame(&mut b, &resp).unwrap();
    let got: Response = read_frame(&mut a).unwrap().unwrap();
    assert!(got.is_ok());
    assert_eq!(got.ms, 1.235);
    assert!(got.error_code().is_none());

    // Clean EOF on a frame boundary is None.
    drop(a);
    assert!(read_frame::<_, Request>(&mut b).unwrap().is_none());

    // A partial length prefix is truncation, not EOF.
    let (mut a, mut b) = transport::pair().unwrap();
    a.write_all(&[0, 0]).unwrap();
    a.shutdown(std::net::Shutdown::Write).unwrap();
    let err = read_frame::<_, Request>(&mut b).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    assert!(err.to_string().contains("length prefix"));

    // Zero length is rejected.
    let (mut a, mut b) = transport::pair().unwrap();
    a.write_all(&0u32.to_be_bytes()).unwrap();
    let err = read_frame::<_, Request>(&mut b).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("length 0"));

    // Declared size above the 32 MiB cap is rejected before allocating.
    let (mut a, mut b) = transport::pair().unwrap();
    a.write_all(&((MAX_FRAME_BYTES + 1) as u32).to_be_bytes())
        .unwrap();
    let err = read_frame::<_, Request>(&mut b).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("exceeds"));

    // A short payload is truncation.
    let (mut a, mut b) = transport::pair().unwrap();
    a.write_all(&10u32.to_be_bytes()).unwrap();
    a.write_all(b"abc").unwrap();
    a.shutdown(std::net::Shutdown::Write).unwrap();
    let err = read_frame::<_, Request>(&mut b).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    assert!(err.to_string().contains("JSON payload"));

    // Write-side limit failures leave the output untouched.
    let mut out = Vec::new();
    let err = write_frame_with_limit(&mut out, &"x".repeat(128), 32).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(out.is_empty());

    // encode_frame produces the same prefix + payload framing.
    let encoded = encode_frame(&Request::new("session.ping", json!({}))).unwrap();
    assert_eq!(
        u32::from_be_bytes(encoded[..4].try_into().unwrap()) as usize,
        encoded.len() - 4
    );
    let decoded: Request = serde_json::from_slice(&encoded[4..]).unwrap();
    assert_eq!(decoded.cmd, "session.ping");

    // Invalid JSON with a valid prefix is a parse error.
    let (mut a, mut b) = transport::pair().unwrap();
    a.write_all(&3u32.to_be_bytes()).unwrap();
    a.write_all(b"{x}").unwrap();
    let err = read_frame::<_, Request>(&mut b).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("invalid JSON frame"));
}

/// Every envelope is a JSON object. serde's derived `Deserialize` also accepts
/// a struct from a JSON array (the sequence form), so a body like `[null, ""]`
/// used to decode as `Request { id: None, cmd: "", .. }`.
#[test]
fn envelopes_must_be_json_objects() {
    use std::io::Cursor;

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    fn request_err(body: &[u8]) -> std::io::Error {
        read_frame::<_, Request>(&mut Cursor::new(frame(body))).expect_err(&format!(
            "request body {:?} must not decode",
            String::from_utf8_lossy(body)
        ))
    }

    // The regression: an array with the struct's fields in order.
    let err = request_err(b"[null,\"\"]");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let err = request_err(b"[\"r1\",\"session.ping\",{},null]");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    // Other JSON shapes are not requests either.
    for body in [&b"\"session.ping\""[..], b"42", b"true", b"null", b"[]"] {
        let err = request_err(body);
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{err}");
    }

    // A JSON object still decodes, defaults included.
    let mut bytes = frame(br#"{"cmd":"session.ping"}"#);
    let got: Request = read_frame(&mut Cursor::new(&mut bytes))
        .unwrap()
        .expect("one frame");
    assert_eq!(got.id, None);
    assert_eq!(got.cmd, "session.ping");
    assert_eq!(got.params, Value::Null);
    assert_eq!(got.token, None);

    let mut bytes =
        frame(br#"{"id":"r1","cmd":"script.run","params":{"code":"return 1"},"token":"t"}"#);
    let got: Request = read_frame(&mut Cursor::new(&mut bytes))
        .unwrap()
        .expect("one frame");
    assert_eq!(got.id.as_deref(), Some("r1"));
    assert_eq!(got.params["code"], "return 1");
    assert_eq!(got.token.as_deref(), Some("t"));

    // Response, ProgressEvent and ErrorBody have the same shape rule.
    let err = read_frame::<_, Response>(&mut Cursor::new(frame(b"[null,true,1.0]")))
        .expect_err("an array must not decode as a Response");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let mut bytes = frame(br#"{"ok":true,"ms":1.0,"result":{}}"#);
    let got: Response = read_frame(&mut Cursor::new(&mut bytes))
        .unwrap()
        .expect("one frame");
    assert!(got.is_ok());

    let err =
        read_frame::<_, ProgressEvent>(&mut Cursor::new(frame(br#"["job",1,1,2,0.5,"render"]"#)))
            .expect_err("an array must not decode as a ProgressEvent");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    let mut bytes = frame(
        br#"{"job_id":"job","frame":1,"frames_done":1,"total_frames":2,"progress":0.5,"stage":"render"}"#,
    );
    let got: ProgressEvent = read_frame(&mut Cursor::new(&mut bytes))
        .unwrap()
        .expect("one frame");
    assert_eq!(got.job_id, "job");

    let err = serde_json::from_slice::<ErrorBody>(br#"["PARSE_ERROR","boom"]"#)
        .expect_err("an array must not decode as an ErrorBody");
    assert!(err.is_data(), "{err}");
    let got: ErrorBody =
        serde_json::from_slice(br#"{"code":"PARSE_ERROR","message":"boom"}"#).unwrap();
    assert_eq!(got.code, ErrorCode::ParseError);
    assert_eq!(got.message, "boom");
}

#[test]
fn config_json_roundtrip_defaults_and_env_overrides() {
    let dir = temp_dir("config");
    let path = dir.join("nested").join("config.json");

    let custom = BaConfig {
        gpu: GpuMode::Off,
        gpu_env: None,
        default_engine: "CYCLES".into(),
        cycles_device: "CUDA".into(),
        cache_dir: Some(dir.join("cache")),
        default_timeout_ms: 1234,
        idle_shutdown_secs: 42,
        log_level: "debug".into(),
        shader_cache_size: 0,
        gpu_slots: 1,
        gpu_min_free_mib: 4000,
        gpu_slot_prefix: Some(dir.join("gpu-slot")),
        gpu_slots_for_cpu_renders: true,
        gpu_priority: [("film-*".to_string(), 10)].into_iter().collect(),
        script_max_source_bytes: 2 << 20,
        script_module_paths: vec![dir.join("kit")],
        tasks: false,
        ..BaConfig::default()
    };
    custom.save_to(&path).unwrap();

    let text = fs::read_to_string(&path).unwrap();
    assert!(text.ends_with('\n'));
    assert!(text.contains("\"gpu_slots\": 1"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config should be private");
    }

    assert_eq!(BaConfig::load_file(&path).unwrap(), custom);

    // Missing fields fall back to defaults through #[serde(default)].
    let partial = dir.join("partial.json");
    fs::write(&partial, "{\"gpu_slots\": 7}").unwrap();
    let loaded = BaConfig::load_file(&partial).unwrap();
    assert_eq!(loaded.gpu_slots, 7);
    assert_eq!(loaded.default_engine, BaConfig::default().default_engine);

    // A missing or blank file is valid and yields defaults.
    assert_eq!(
        BaConfig::load_file(dir.join("does-not-exist.json")).unwrap(),
        BaConfig::default()
    );
    let blank = dir.join("blank.json");
    fs::write(&blank, "  \n\t").unwrap();
    assert_eq!(BaConfig::load_file(&blank).unwrap(), BaConfig::default());

    let bad = dir.join("bad.json");
    fs::write(&bad, "{not json").unwrap();
    assert!(matches!(
        BaConfig::load_file(&bad),
        Err(ConfigError::Parse { .. })
    ));

    let values = [
        ("BAKU_DEFAULT_ENGINE", "BLENDER_EEVEE_NEXT"),
        ("BAKU_CYCLES_DEVICE", "OPTIX"),
        ("BAKU_CACHE_DIR", "/tmp/ba-cache"),
        ("BAKU_DEFAULT_TIMEOUT_MS", "9000"),
        ("BAKU_IDLE_SHUTDOWN_SECS", "0"),
        ("BAKU_LOG_LEVEL", "trace"),
    ];
    let mut config = BaConfig::default();
    config
        .apply_env_overrides_with(|name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        })
        .unwrap();
    assert_eq!(config.default_engine, "BLENDER_EEVEE_NEXT");
    // Deprecated BA_INIT_GPU alias still maps to gpu when BAKU_GPU is unset.
    let mut legacy_gpu_cfg = BaConfig::default();
    legacy_gpu_cfg
        .apply_env_overrides_with(|name| (name == "BA_INIT_GPU").then(|| "1".to_string()))
        .unwrap();
    assert_eq!(legacy_gpu_cfg.gpu, GpuMode::On);
    assert_eq!(legacy_gpu_cfg.gpu_env.as_deref(), Some("BA_INIT_GPU=1"));
    // Canonical BAKU_GPU takes precedence over deprecated BA_INIT_GPU.
    let mut prec_cfg = BaConfig::default();
    prec_cfg
        .apply_env_overrides_with(|name| match name {
            "BAKU_GPU" => Some("0".to_string()),
            "BA_INIT_GPU" => Some("1".to_string()),
            _ => None,
        })
        .unwrap();
    assert_eq!(prec_cfg.gpu, GpuMode::Off);
    assert_eq!(config.cycles_device, "OPTIX");
    assert_eq!(
        config.cache_dir.as_deref(),
        Some(std::path::Path::new("/tmp/ba-cache"))
    );
    assert_eq!(config.default_timeout_ms, 9000);
    assert_eq!(config.idle_shutdown_secs, 0);
    assert_eq!(config.log_level, "trace");

    // An empty cache dir disables the cache; whitespace is trimmed.
    let mut config = BaConfig::default();
    config
        .apply_env_overrides_with(|name| (name == "BAKU_CACHE_DIR").then(|| "   ".to_string()))
        .unwrap();
    assert_eq!(config.cache_dir, None);

    // Bad values are reported with the variable name.
    let mut config = BaConfig::default();
    let err = config
        .apply_env_overrides_with(|name| (name == "BAKU_GPU_SLOTS").then(|| "many".to_string()))
        .unwrap_err();
    assert!(matches!(err, ConfigError::InvalidEnv { var, .. } if var == "BAKU_GPU_SLOTS"));
    assert!(err.to_string().contains("expected a"));

    let err = config
        .apply_env_overrides_with(|name| {
            (name == "BAKU_GPU_SLOTS_FOR_CPU_RENDERS").then(|| "sometimes".to_string())
        })
        .unwrap_err();
    assert!(matches!(err, ConfigError::InvalidEnv { var, .. }
            if var == "BAKU_GPU_SLOTS_FOR_CPU_RENDERS"));

    let mut config = BaConfig::default();
    assert_eq!(config.shader_cache_size, 4 * 1024 * 1024 * 1024);
    config
        .apply_env_overrides_with(|name| {
            (name == "BAKU_SHADER_CACHE_SIZE").then(|| "0".to_string())
        })
        .unwrap();
    assert_eq!(config.shader_cache_size, 0);

    let mut config = BaConfig::default();
    config
        .apply_env_overrides_with(|name| {
            (name == "BAKU_SCRIPT_MAX_SOURCE_BYTES").then(|| "2048".to_string())
        })
        .unwrap();
    assert_eq!(config.script_max_source_bytes, 2048);

    let mut config = BaConfig::default();
    assert_eq!((config.gpu_slots, config.gpu_min_free_mib), (2, 0));
    config
        .apply_env_overrides_with(|name| match name {
            "BAKU_GPU_SLOTS" => Some("1".to_string()),
            "BAKU_GPU_MIN_FREE_MIB" => Some("4000".to_string()),
            "BAKU_GPU_SLOT_PREFIX" => Some("/tmp/x-gpu-slot".to_string()),
            "BAKU_GPU_SLOTS_FOR_CPU_RENDERS" => Some("yes".to_string()),
            _ => None,
        })
        .unwrap();
    assert_eq!((config.gpu_slots, config.gpu_min_free_mib), (1, 4000));
    assert_eq!(
        config.gpu_slot_prefix.as_deref(),
        Some(std::path::Path::new("/tmp/x-gpu-slot"))
    );
    assert!(config.gpu_slots_for_cpu_renders);

    assert_eq!(ENV_OVERRIDES.len(), 15);
    assert!(BaConfig::config_path().ends_with("config.json"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shm_mesh_codec_roundtrip_and_validation() {
    let mesh = MeshBuffers::new(
        vec![
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0, 0.5, 0.5, 1.0,
        ],
        vec![0, 1, 2, 3, 0, 3, 4],
        vec![4, 3],
    );
    mesh.validate().unwrap();
    assert_eq!(mesh.vertex_count(), 5);
    assert_eq!(mesh.face_count(), 2);
    let expected_len = mesh.encoded_len().unwrap();
    assert_eq!(expected_len, 44 + 5 * 3 * 4 + 7 * 4 + 2 * 4);

    let dir = temp_dir("shm");
    let path = dir.join("mesh-cube.bin");
    write_mesh_shm_to(&path, &mesh).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().len(), expected_len);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "mesh buffers should be private");
    }
    let bytes = fs::read(&path).unwrap();
    assert_eq!(&bytes[..8], b"BAMESH01");
    assert_eq!(u32::from_le_bytes(bytes[8..12].try_into().unwrap()), 1);
    assert_eq!(u64::from_le_bytes(bytes[12..20].try_into().unwrap()), 5);

    let loaded = read_mesh_shm(&path).unwrap();
    assert_eq!(loaded, mesh);

    // Triangle convenience constructor.
    let triangles = MeshBuffers::from_triangles(
        vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0],
        vec![0, 1, 2],
    );
    triangles.validate().unwrap();
    assert_eq!(triangles.face_sizes, vec![3]);
    assert_eq!(triangles.encoded_len().unwrap(), 44 + 9 * 4 + 3 * 4 + 4);

    // Named buffers land in the shared-memory base dir with a sanitized name.
    let named = write_mesh_shm("rs01/test mesh", &triangles).unwrap();
    assert!(named.starts_with(scratch_dir()));
    let name = named.file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("mesh-rs01_test_mesh-"));
    assert!(name.ends_with(".bin"));
    assert_eq!(read_mesh_shm(&named).unwrap(), triangles);
    remove_mesh_shm(&named).unwrap();
    assert!(read_mesh_shm(&named).is_err());

    // Structural validation.
    assert!(
        MeshBuffers::new(vec![0.0; 4], vec![], vec![])
            .validate()
            .is_err()
    );
    assert!(
        MeshBuffers::new(vec![0.0; 9], vec![0, 1, 2], vec![0])
            .validate()
            .is_err()
    );
    assert!(
        MeshBuffers::new(vec![0.0; 9], vec![0, 1, 9], vec![3])
            .validate()
            .is_err()
    );
    assert!(
        MeshBuffers::new(vec![0.0; 9], vec![0, 1, 2], vec![3, 3])
            .validate()
            .is_err()
    );
    assert!(
        MeshBuffers::new(vec![0.0; 9], vec![0, 1, 2], vec![])
            .validate()
            .is_err()
    );

    // Corrupt payload detected by checksum.
    let corrupt = dir.join("corrupt.bin");
    let mut corrupted = bytes.clone();
    let last = corrupted.len() - 1;
    corrupted[last] ^= 0xff;
    fs::write(&corrupt, &corrupted).unwrap();
    assert!(matches!(
        read_mesh_shm(&corrupt),
        Err(ShmError::Checksum { .. })
    ));

    // Bad magic.
    let magic = dir.join("magic.bin");
    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    fs::write(&magic, &bad_magic).unwrap();
    assert!(matches!(read_mesh_shm(&magic), Err(ShmError::BadMagic)));

    // Unsupported version is rejected before payload parsing.
    let version = dir.join("version.bin");
    let mut bad_version = bytes.clone();
    bad_version[8..12].copy_from_slice(&2u32.to_le_bytes());
    fs::write(&version, &bad_version).unwrap();
    assert!(matches!(
        read_mesh_shm(&version),
        Err(ShmError::UnsupportedVersion(2))
    ));

    // Truncated, trailing and header-only inputs.
    let truncated = dir.join("truncated.bin");
    fs::write(&truncated, &bytes[..bytes.len() - 1]).unwrap();
    assert!(matches!(
        read_mesh_shm(&truncated),
        Err(ShmError::Truncated { .. })
    ));
    let trailing = dir.join("trailing.bin");
    let mut extra = bytes.clone();
    extra.push(0);
    fs::write(&trailing, &extra).unwrap();
    assert!(matches!(
        read_mesh_shm(&trailing),
        Err(ShmError::Trailing { .. })
    ));
    let short = dir.join("short.bin");
    fs::write(&short, &bytes[..20]).unwrap();
    assert!(matches!(
        read_mesh_shm(&short),
        Err(ShmError::Truncated { expected: 44, .. })
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn shm_rejects_faces_with_fewer_than_three_vertices() {
    // Blender faces need at least 3 loops, so 1- and 2-vertex faces must be
    // rejected by validate(), by the writer and by the reader.
    for size in [1, 2] {
        // Only the first "size" indices are described by the face sizes.
        let mesh = MeshBuffers::new(
            vec![0.0; 9],
            vec![0, 1][..size as usize].to_vec(),
            vec![size],
        );
        let err = mesh.validate().unwrap_err();
        assert!(
            matches!(err, ShmError::Invalid(ref message) if message.contains("at least 3")),
            "face size {size} should be rejected, got {err:?}"
        );
    }

    let mesh = MeshBuffers::new(vec![0.0; 9], vec![0, 1], vec![2]);
    let dir = temp_dir("shm-short-face");
    let path = dir.join("short-face.bin");
    assert!(write_mesh_shm_to(&path, &mesh).is_err());
    assert!(!path.exists(), "the writer must not create a rejected file");

    // A hand-encoded buffer with a 2-vertex face (valid checksum) must also be
    // refused on read, so a file from another writer cannot smuggle it in.
    let mut bytes = Vec::new();
    let mut header = [0u8; 44];
    header[..8].copy_from_slice(b"BAMESH01");
    header[8..12].copy_from_slice(&1u32.to_le_bytes());
    header[12..20].copy_from_slice(&3u64.to_le_bytes());
    header[20..28].copy_from_slice(&1u64.to_le_bytes());
    header[28..36].copy_from_slice(&2u64.to_le_bytes());
    for _ in 0..9 {
        bytes.extend_from_slice(&0.0f32.to_le_bytes());
    }
    for index in [0i32, 1] {
        bytes.extend_from_slice(&index.to_le_bytes());
    }
    bytes.extend_from_slice(&2i32.to_le_bytes());
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &byte in header[..36].iter().chain(bytes.iter()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    header[36..44].copy_from_slice(&hash.to_le_bytes());
    let mut file = header.to_vec();
    file.extend_from_slice(&bytes);
    let encoded = dir.join("encoded-short-face.bin");
    fs::write(&encoded, &file).unwrap();

    let err = read_mesh_shm(&encoded).unwrap_err();
    assert!(
        matches!(err, ShmError::Invalid(ref message) if message.contains("at least 3")),
        "reader should reject a 2-vertex face, got {err:?}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn error_codes_and_fix_hints() {
    let codes = [
        ErrorCode::AuthError,
        ErrorCode::ParseError,
        ErrorCode::UnknownCommand,
        ErrorCode::ValidationError,
        ErrorCode::NotFound,
        ErrorCode::InvalidState,
        ErrorCode::DriverUnsafe,
        ErrorCode::BlenderError,
        ErrorCode::JobCancelled,
        ErrorCode::Timeout,
        ErrorCode::InternalError,
    ];
    for code in codes {
        assert!(!code.fix_hint().is_empty(), "{code:?} needs a fix hint");
        assert_eq!(
            serde_json::to_value(code).unwrap(),
            Value::String(code.as_str().to_string())
        );
        assert_eq!(code.to_string(), code.as_str());

        let err = CommandError::new(code, "boom").to_body();
        assert_eq!(err.code, code);
        assert_eq!(err.fix_hint.as_deref(), Some(code.fix_hint()));
        assert_eq!(err.effective_fix_hint(), code.fix_hint());
        assert_eq!(err.message, "boom");
    }

    assert!(ErrorCode::Timeout.is_retryable());
    assert!(ErrorCode::InternalError.is_retryable());
    assert!(!ErrorCode::ValidationError.is_retryable());

    let err = CommandError::new(ErrorCode::NotFound, "no such object")
        .with_fix_hint("Call scene.inspect first.")
        .with_details(json!({"name": "Ghost"}));
    let body = err.to_body();
    assert_eq!(body.fix_hint.as_deref(), Some("Call scene.inspect first."));
    assert_eq!(body.effective_fix_hint(), "Call scene.inspect first.");
    assert_eq!(body.details.unwrap()["name"], "Ghost");

    let body = ErrorBody::new(ErrorCode::ValidationError, "bad")
        .with_details(json!({"errors": ["params.name"]}));
    assert_eq!(
        body.effective_fix_hint(),
        ErrorCode::ValidationError.fix_hint()
    );

    // Wire round-trip includes the hint and omits empty details.
    let encoded = serde_json::to_value(err.to_body()).unwrap();
    assert_eq!(encoded["code"], "NOT_FOUND");
    assert_eq!(encoded["fix_hint"], "Call scene.inspect first.");
    assert!(encoded.get("details").is_some());
}

#[test]
fn status_and_progress_envelopes() {
    let statuses = [
        (JobStatus::Queued, "queued"),
        (JobStatus::Running, "running"),
        (JobStatus::Succeeded, "succeeded"),
        (JobStatus::Failed, "failed"),
        (JobStatus::Cancelled, "cancelled"),
        (JobStatus::TimedOut, "timed_out"),
    ];
    for (status, wire) in statuses {
        assert_eq!(
            serde_json::to_value(status).unwrap(),
            Value::String(wire.into())
        );
        assert_eq!(
            serde_json::from_value::<JobStatus>(Value::String(wire.into())).unwrap(),
            status
        );
        assert_eq!(status.as_str(), wire);
        assert_eq!(status.to_string(), wire);
    }
    assert_eq!(JobStatus::default(), JobStatus::Queued);
    assert!(JobStatus::Queued.is_active());
    assert!(JobStatus::Running.is_active());
    assert!(!JobStatus::Running.is_terminal());
    assert!(JobStatus::Succeeded.is_terminal());
    assert!(JobStatus::Failed.is_terminal());
    assert!(JobStatus::Cancelled.is_terminal());
    assert!(JobStatus::TimedOut.is_terminal());
    assert_eq!(
        serde_json::from_value::<JobStatus>(json!("completed")).unwrap(),
        JobStatus::Succeeded
    );

    let event = ProgressEvent::new("job-1", 4, 3, 10, "render");
    assert!((event.progress - 0.3).abs() < 1e-6);
    assert!((event.percent() - 30.0).abs() < 1e-4);
    assert!(!event.is_complete());
    assert_eq!(event.frame, 4);
    assert_eq!(event.stage, "render");

    let done = ProgressEvent::new("job-1", 10, 10, 10, "done");
    assert_eq!(done.progress, 1.0);
    assert!(done.is_complete());

    let over = ProgressEvent::new("job-1", 99, 20, 10, "done");
    assert_eq!(over.progress, 1.0);
    assert_eq!(over.percent(), 100.0);

    let under = ProgressEvent::new("job-1", 1, -5, 10, "starting");
    assert_eq!(under.progress, 0.0);

    let zero = ProgressEvent::new("job-1", 0, 0, 0, "idle");
    assert_eq!(zero.progress, 0.0);
    assert!(!zero.is_complete());

    let encoded = serde_json::to_value(&event).unwrap();
    assert_eq!(encoded["job_id"], "job-1");
    let decoded: ProgressEvent = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, event);

    let err = ErrorBody::new(ErrorCode::JobCancelled, "cancelled by user");
    let resp = Response::err(Some("job-1".into()), err, f64::NAN);
    assert!(!resp.is_ok());
    assert_eq!(resp.error_code(), Some(ErrorCode::JobCancelled));
    assert_eq!(resp.ms, 0.0);
    assert!(resp.result.is_none());
}

#[test]
fn gpu_mode_defaults_to_auto_and_explains_its_decision() {
    let device = || Some("GPU render node /dev/dri/renderD128".to_string());
    let no_device = || None;

    let auto = BaConfig::default();
    assert_eq!(auto.gpu, GpuMode::Auto);
    assert_eq!(
        auto.gpu_decision(device),
        GpuDecision {
            enabled: true,
            reason: "config gpu=auto: GPU render node /dev/dri/renderD128".into()
        }
    );
    assert_eq!(
        auto.gpu_decision(no_device),
        GpuDecision {
            enabled: false,
            reason: "config gpu=auto: no usable GPU device".into()
        }
    );

    // Explicit config never probes.
    let off = BaConfig {
        gpu: GpuMode::Off,
        ..BaConfig::default()
    };
    let decision = off.gpu_decision(|| panic!("gpu=false must not probe"));
    assert_eq!(decision.reason, "config gpu=false");
    assert!(!decision.enabled);

    // BAKU_GPU wins over the file, either way.
    let mut env_off = BaConfig {
        gpu: GpuMode::On,
        ..BaConfig::default()
    };
    env_off
        .apply_env_overrides_with(|name| (name == "BAKU_GPU").then(|| "0".to_string()))
        .unwrap();
    let decision = env_off.gpu_decision(device);
    assert!(!decision.enabled);
    assert_eq!(decision.reason, "env BAKU_GPU=0");
    let mut env_on = BaConfig {
        gpu: GpuMode::Off,
        ..BaConfig::default()
    };
    env_on
        .apply_env_overrides_with(|name| (name == "BAKU_GPU").then(|| "1".to_string()))
        .unwrap();
    assert!(env_on.gpu_decision(no_device).enabled);
    let mut env_auto = BaConfig {
        gpu: GpuMode::Off,
        ..BaConfig::default()
    };
    env_auto
        .apply_env_overrides_with(|name| (name == "BAKU_GPU").then(|| "auto".to_string()))
        .unwrap();
    assert_eq!(
        env_auto.gpu_decision(no_device).reason,
        "env BAKU_GPU=auto: no usable GPU device"
    );

    // JSON: "auto", true or false; older files with a boolean still load.
    for (json, mode) in [
        (r#"{"gpu": "auto"}"#, GpuMode::Auto),
        (r#"{"gpu": true}"#, GpuMode::On),
        (r#"{"gpu": false}"#, GpuMode::Off),
        ("{}", GpuMode::Auto),
    ] {
        let cfg: BaConfig = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.gpu, mode, "{json}");
    }
    assert!(serde_json::from_str::<BaConfig>(r#"{"gpu": "sometimes"}"#).is_err());
    assert_eq!(
        serde_json::to_value(BaConfig::default()).unwrap()["gpu"],
        serde_json::json!("auto")
    );
    assert!(
        serde_json::to_value(BaConfig::default())
            .unwrap()
            .get("gpu_env")
            .is_none()
    );
}
