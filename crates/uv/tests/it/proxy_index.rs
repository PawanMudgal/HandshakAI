use std::path::Path;

use anyhow::{Context as _, Result, anyhow};
use assert_fs::prelude::*;
use async_zip::base::write::ZipFileWriter;
use async_zip::{Compression, ZipEntryBuilder};
use indoc::formatdoc;
use insta::allow_duplicates;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wiremock::matchers::{basic_auth, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use uv_static::EnvVars;
use uv_test::{TestContext, uv_snapshot};

const WHEEL_FILENAME: &str = "basic_package-0.1.0-py3-none-any.whl";
const WHEEL_HASH: &str = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82";
const WHEEL_METADATA: &str = "Metadata-Version: 2.3\nName: basic-package\nVersion: 0.1.0\n";
const SOURCE_FILENAME: &str = "basic_package-0.1.0.tar.gz";

#[derive(Clone, Copy)]
enum ArtifactKind {
    Wheel,
    Source,
}

impl ArtifactKind {
    fn package(self) -> &'static str {
        match self {
            Self::Wheel => "basic-package",
            Self::Source => "source-package",
        }
    }

    fn version(self) -> &'static str {
        match self {
            Self::Wheel => "0.1.0",
            Self::Source => "1.0.0",
        }
    }

    fn filename(self) -> &'static str {
        match self {
            Self::Wheel => WHEEL_FILENAME,
            Self::Source => "source_package-1.0.0.zip",
        }
    }

    fn lock_key(self) -> &'static str {
        match self {
            Self::Wheel => "wheels",
            Self::Source => "sdist",
        }
    }

    fn advertised_file(self, url: &str, hash: Option<&str>) -> Value {
        advertised_file(self.filename(), url, hash)
    }

    async fn bytes(self, context: &TestContext) -> Result<Vec<u8>> {
        match self {
            Self::Wheel => fixture(context, self.filename()),
            Self::Source => self_contained_source().await,
        }
    }
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn fixture(context: &TestContext, filename: &str) -> Result<Vec<u8>> {
    fs_err::read(context.workspace_root.join("test/links").join(filename))
        .with_context(|| format!("failed to read package fixture `{filename}`"))
}

fn advertised_file(filename: &str, url: &str, hash: Option<&str>) -> Value {
    let hashes = hash.map_or_else(|| json!({}), |hash| json!({ "sha256": hash }));
    let mut file = json!({
        "filename": filename,
        "url": url,
        "hashes": hashes,
    });
    if Path::new(filename)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("whl"))
    {
        file["core-metadata"] = json!(true);
    }
    file
}

async fn mount_simple(server: &MockServer, package: &str, files: Vec<Value>, requests: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/simple/{package}/")))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "meta": { "api-version": "1.1" },
                    "name": package,
                    "files": files,
                })
                .to_string(),
                "application/vnd.pypi.simple.v1+json",
            ),
        )
        .expect(requests)
        .mount(server)
        .await;
}

async fn mount_metadata(server: &MockServer, filename: &str, metadata: &str, requests: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/files/{filename}.metadata")))
        .respond_with(ResponseTemplate::new(200).set_body_string(metadata))
        .expect(requests)
        .mount(server)
        .await;
}

async fn mount_artifact(server: &MockServer, filename: &str, artifact: Vec<u8>, requests: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/files/{filename}")))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(artifact))
        .expect(requests)
        .mount(server)
        .await;
}

async fn assert_no_requests(server: &MockServer, name: &str) -> Result<()> {
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("{name} should record requests"))?;
    assert!(
        requests.is_empty(),
        "{name} unexpectedly received requests: {requests:?}"
    );
    Ok(())
}

async fn assert_requested_once(server: &MockServer, expected: &str) -> Result<()> {
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("server should record requests"))?;
    let count = requests
        .iter()
        .filter(|request| request.url.path() == expected)
        .count();
    assert_eq!(
        count, 1,
        "expected exactly one request to `{expected}`, received: {requests:?}"
    );
    Ok(())
}

struct ProxyConfiguration<'a> {
    canonical_index_url: String,
    canonical_artifact_url: String,
    physical_index_url: String,
    physical_artifact_url: String,
    dependency: &'a str,
    dependency_metadata: Option<(&'a str, &'a str)>,
}

impl ProxyConfiguration<'_> {
    fn write(self, context: &TestContext) -> Result<()> {
        let Self {
            canonical_index_url,
            canonical_artifact_url,
            physical_index_url,
            physical_artifact_url,
            dependency,
            dependency_metadata,
        } = self;
        let dependency_metadata =
            dependency_metadata.map_or_else(String::new, |(name, version)| {
                formatdoc! {r#"
                [[tool.uv.dependency-metadata]]
                name = "{name}"
                version = "{version}"
                requires-dist = []
                "#}
            });

        context
            .temp_dir
            .child("pyproject.toml")
            .write_str(&formatdoc! {r#"
                [project]
                name = "project"
                version = "0.1.0"
                requires-python = ">=3.12"
                dependencies = ["{dependency}"]

                [[tool.uv.index]]
                name = "canonical"
                url = "{canonical_index_url}/simple/"
                artifact-base-url = "{canonical_artifact_url}/packages/"
                default = true

                [[tool.uv.index]]
                name = "socket"
                url = "{physical_index_url}/simple/"
                artifact-base-url = "{physical_artifact_url}/files/"
                proxy-for = "canonical"

                {dependency_metadata}
                "#,
            })?;
        Ok(())
    }
}

fn write_implicit_pypi_configuration(
    context: &TestContext,
    physical_index: &MockServer,
    physical_artifacts: &MockServer,
    dependency: &str,
) -> Result<()> {
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
            [project]
            name = "project"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["{dependency}"]

            [[tool.uv.index]]
            name = "socket"
            url = "{}/simple/"
            artifact-base-url = "{}/files/"
            proxy-for = "pypi"
            "#,
            physical_index.uri(),
            physical_artifacts.uri(),
        })?;
    Ok(())
}

fn write_frozen_lock(
    context: &TestContext,
    canonical_index: &MockServer,
    package: &str,
    version: &str,
    artifact_key: &str,
    artifact_url: &str,
    artifact_hash: &str,
) -> Result<()> {
    write_frozen_lock_for_registry(
        context,
        &format!("{}/simple/", canonical_index.uri()),
        package,
        version,
        artifact_key,
        artifact_url,
        artifact_hash,
    )
}

fn write_frozen_lock_for_registry(
    context: &TestContext,
    canonical_index: &str,
    package: &str,
    version: &str,
    artifact_key: &str,
    artifact_url: &str,
    artifact_hash: &str,
) -> Result<()> {
    let artifact = match artifact_key {
        "wheels" => formatdoc! {r#"
            wheels = [
                {{ url = "{artifact_url}", hash = "sha256:{artifact_hash}" }},
            ]
            "#},
        "sdist" => {
            format!(r#"sdist = {{ url = "{artifact_url}", hash = "sha256:{artifact_hash}" }}"#)
        }
        key => anyhow::bail!("unsupported locked artifact kind `{key}`"),
    };

    context
        .temp_dir
        .child("uv.lock")
        .write_str(&formatdoc! {r#"
            version = 1
            revision = 3
            requires-python = ">=3.12"

            [[package]]
            name = "{package}"
            version = "{version}"
            source = {{ registry = "{canonical_index}" }}
            {artifact}

            [[package]]
            name = "project"
            version = "0.1.0"
            source = {{ virtual = "." }}
            dependencies = [
                {{ name = "{package}" }},
            ]

            [package.metadata]
            requires-dist = [{{ name = "{package}", specifier = "=={version}" }}]
            "#,
        })?;
    Ok(())
}

async fn self_contained_source() -> Result<Vec<u8>> {
    let files = [
        (
            "source_package-1.0.0/pyproject.toml",
            formatdoc! {r#"
                [project]
                name = "source-package"
                version = "1.0.0"

                [build-system]
                requires = []
                build-backend = "backend"
                backend-path = ["."]
                "#},
        ),
        (
            "source_package-1.0.0/backend.py",
            formatdoc! {r#"
                import pathlib
                import zipfile


                def build_wheel(wheel_directory, config_settings=None, metadata_directory=None):
                    wheel_name = "source_package-1.0.0-py3-none-any.whl"
                    wheel_path = pathlib.Path(wheel_directory, wheel_name)
                    records = [
                        ("source_package/__init__.py", b""),
                        (
                            "source_package-1.0.0.dist-info/METADATA",
                            b"Metadata-Version: 2.1\nName: source-package\nVersion: 1.0.0\n",
                        ),
                        (
                            "source_package-1.0.0.dist-info/WHEEL",
                            b"Wheel-Version: 1.0\nGenerator: uv-test\nRoot-Is-Purelib: true\nTag: py3-none-any\n",
                        ),
                    ]
                    with zipfile.ZipFile(wheel_path, "w") as wheel:
                        for path, contents in records:
                            wheel.writestr(path, contents)
                        record = "\n".join(f"{{path}},," for path, _ in records)
                        wheel.writestr(
                            "source_package-1.0.0.dist-info/RECORD",
                            record + "\nsource_package-1.0.0.dist-info/RECORD,,\n",
                        )
                    return wheel_name
                "#},
        ),
    ];

    let mut archive = ZipFileWriter::new(Vec::new());
    for (filename, contents) in files {
        archive
            .write_entry_whole(
                ZipEntryBuilder::new(filename.into(), Compression::Stored),
                contents.as_bytes(),
            )
            .await?;
    }
    Ok(archive.close().await?)
}

#[tokio::test]
async fn proxy_index_implicitly_routes_pypi_without_a_second_resolution_index() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let source = fixture(&context, SOURCE_FILENAME)?;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![
            advertised_file(
                WHEEL_FILENAME,
                &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
                Some(WHEEL_HASH),
            ),
            advertised_file(
                SOURCE_FILENAME,
                &format!("{}/files/{SOURCE_FILENAME}", physical_artifacts.uri()),
                Some(&sha256(&source)),
            ),
        ],
        1,
    )
    .await;
    mount_metadata(&physical_artifacts, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    write_implicit_pypi_configuration(
        &context,
        &physical_index,
        &physical_artifacts,
        "basic-package==0.1.0",
    )?;

    uv_snapshot!(context.filters(), context.lock().env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let lock = context.read("uv.lock");
    let lock_document: toml::Value = toml::from_str(&lock)?;
    let package = lock_document
        .get("package")
        .and_then(toml::Value::as_array)
        .and_then(|packages| {
            packages.iter().find(|package| {
                package.get("name").and_then(toml::Value::as_str) == Some("basic-package")
            })
        })
        .ok_or_else(|| anyhow!("canonical PyPI lock does not contain `basic-package`"))?;
    assert_eq!(
        package
            .get("source")
            .and_then(|source| source.get("registry"))
            .and_then(toml::Value::as_str)
            .map(|registry| registry.trim_end_matches('/')),
        Some("https://pypi.org/simple"),
        "a proxy must route implicit PyPI, not become a second resolution index",
    );
    assert_eq!(
        package
            .get("wheels")
            .and_then(toml::Value::as_array)
            .and_then(|wheels| wheels.first())
            .and_then(|wheel| wheel.get("url"))
            .and_then(toml::Value::as_str),
        Some(format!("https://files.pythonhosted.org/packages/{WHEEL_FILENAME}").as_str()),
        "implicit PyPI must provide the canonical wheel artifact base",
    );
    assert_eq!(
        package
            .get("sdist")
            .and_then(|source| source.get("url"))
            .and_then(toml::Value::as_str),
        Some(format!("https://files.pythonhosted.org/packages/{SOURCE_FILENAME}").as_str()),
        "implicit PyPI must provide the canonical source artifact base",
    );
    assert!(!lock.contains(&physical_index.uri()));
    assert!(!lock.contains(&physical_artifacts.uri()));

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_is_ignored_when_indexes_are_disabled() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    write_implicit_pypi_configuration(
        &context,
        &physical_index,
        &physical_artifacts,
        "basic-package==0.1.0",
    )?;

    uv_snapshot!(context.filters(), context
        .lock()
        .arg("--no-index")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @r"
    exit_code: 1 (failure)
    ----- stderr -----
      × No solution found when resolving dependencies:
      ╰─▶ Because basic-package was not found in the provided package locations and your project depends on basic-package==0.1.0, we can conclude that your project's requirements are unsatisfiable.

    hint: Packages were unavailable because index lookups were disabled and no additional package locations were provided (try: `--find-links <uri>`)
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_no_requests(&physical_index, "physical Simple index").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_locks_canonical_urls_without_origin_requests() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let source = fixture(&context, SOURCE_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![
            advertised_file(
                WHEEL_FILENAME,
                &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
                Some(WHEEL_HASH),
            ),
            advertised_file(
                SOURCE_FILENAME,
                &format!("{}/files/{SOURCE_FILENAME}", physical_artifacts.uri()),
                Some(&sha256(&source)),
            ),
        ],
        1,
    )
    .await;
    mount_metadata(&physical_artifacts, WHEEL_FILENAME, WHEEL_METADATA, 1).await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index.uri(),
        physical_artifact_url: physical_artifacts.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;

    uv_snapshot!(context.filters(), context.lock().env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let lock = context.read("uv.lock");
    let lock_document: toml::Value = toml::from_str(&lock)?;
    let package = lock_document
        .get("package")
        .and_then(toml::Value::as_array)
        .and_then(|packages| {
            packages.iter().find(|package| {
                package.get("name").and_then(toml::Value::as_str) == Some("basic-package")
            })
        })
        .ok_or_else(|| anyhow!("canonical lock does not contain `basic-package`"))?;
    assert_eq!(
        package
            .get("source")
            .and_then(|source| source.get("registry"))
            .and_then(toml::Value::as_str)
            .map(|registry| registry.trim_end_matches('/')),
        Some(format!("{}/simple", canonical_index.uri()).as_str()),
        "the canonical index, not the physical index, must own the locked package",
    );
    assert_eq!(
        package
            .get("wheels")
            .and_then(toml::Value::as_array)
            .and_then(|wheels| wheels.first())
            .and_then(|wheel| wheel.get("url"))
            .and_then(toml::Value::as_str),
        Some(format!("{}/packages/{WHEEL_FILENAME}", canonical_artifacts.uri()).as_str()),
        "wheel URLs must be canonical before lock serialization",
    );
    assert_eq!(
        package
            .get("sdist")
            .and_then(|source| source.get("url"))
            .and_then(toml::Value::as_str),
        Some(format!("{}/packages/{SOURCE_FILENAME}", canonical_artifacts.uri()).as_str()),
        "source URLs must be canonical before lock serialization",
    );
    assert!(!lock.contains(&physical_index.uri()));
    assert!(!lock.contains(&physical_artifacts.uri()));

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_reports_physical_authentication_errors_without_origin_requests() -> Result<()>
{
    for status in [401, 403] {
        let context = uv_test::test_context!("3.12");
        let canonical_index = MockServer::start().await;
        let canonical_artifacts = MockServer::start().await;
        let physical_index = MockServer::start().await;
        let physical_artifacts = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/simple/basic-package/"))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&physical_index)
            .await;
        ProxyConfiguration {
            canonical_index_url: canonical_index.uri(),
            canonical_artifact_url: canonical_artifacts.uri(),
            physical_index_url: physical_index.uri(),
            physical_artifact_url: physical_artifacts.uri(),
            dependency: "basic-package==0.1.0",
            dependency_metadata: None,
        }
        .write(&context)?;

        let physical_index_url = physical_index.uri();
        let mut filters = context.filters();
        filters.insert(0, (physical_index_url.as_str(), "[PHYSICAL_INDEX]"));

        let mut command = context.lock();
        command.env_remove(EnvVars::UV_EXCLUDE_NEWER);
        match status {
            401 => {
                uv_snapshot!(filters, command, @r"
                exit_code: 1 (failure)
                ----- stderr -----
                  × No solution found when resolving dependencies:
                  ╰─▶ Because basic-package was not found in the package registry and your project depends on basic-package==0.1.0, we can conclude that your project's requirements are unsatisfiable.

                hint: An index URL ([PHYSICAL_INDEX]/simple/) could not be queried due to a lack of valid authentication credentials (401 Unauthorized)
                ");
            }
            403 => {
                uv_snapshot!(filters, command, @r"
                exit_code: 1 (failure)
                ----- stderr -----
                  × No solution found when resolving dependencies:
                  ╰─▶ Because basic-package was not found in the package registry and your project depends on basic-package==0.1.0, we can conclude that your project's requirements are unsatisfiable.

                hint: An index ([PHYSICAL_INDEX]/simple/) returned a 403 Forbidden error. Check that the index URL is correct and the credentials are valid.
                ");
            }
            _ => anyhow::bail!("unsupported proxy authentication status `{status}`"),
        }

        assert!(!context.temp_dir.child("uv.lock").exists());
        assert_requested_once(&physical_index, "/simple/basic-package/").await?;
        assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
        assert_no_requests(&canonical_index, "canonical Simple index").await?;
        assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    }

    Ok(())
}

#[tokio::test]
async fn proxy_index_authenticates_split_physical_hosts_without_leaking_credentials() -> Result<()>
{
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let username = "proxy-user";
    let password = "proxy-secret";
    let physical_index_url = format!("http://{username}:{password}@{}", physical_index.address());
    let physical_artifact_url = format!(
        "http://{username}:{password}@{}",
        physical_artifacts.address()
    );

    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .and(basic_auth(username, password))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "meta": { "api-version": "1.1" },
                    "name": "basic-package",
                    "files": [advertised_file(
                        WHEEL_FILENAME,
                        &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
                        Some(WHEEL_HASH),
                    )],
                })
                .to_string(),
                "application/vnd.pypi.simple.v1+json",
            ),
        )
        .expect(1)
        .mount(&physical_index)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("/files/{WHEEL_FILENAME}.metadata")))
        .and(basic_auth(username, password))
        .respond_with(ResponseTemplate::new(200).set_body_string(WHEEL_METADATA))
        .expect(1)
        .mount(&physical_artifacts)
        .await;

    Mock::given(method("GET"))
        .and(path(format!("/files/{WHEEL_FILENAME}")))
        .and(basic_auth(username, password))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel))
        .expect(1)
        .mount(&physical_artifacts)
        .await;

    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url,
        physical_artifact_url,
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;

    uv_snapshot!(context.filters(), context.lock().env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let lock = context.read("uv.lock");
    assert!(
        lock.contains(&format!(
            "{}/packages/{WHEEL_FILENAME}",
            canonical_artifacts.uri()
        )),
        "the lock must contain the canonical artifact URL: {lock}",
    );
    assert!(!lock.contains(&physical_index.uri()));
    assert!(!lock.contains(&physical_artifacts.uri()));
    assert!(!lock.contains(username));
    assert!(!lock.contains(password));

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_authenticates_same_origin_paths_with_distinct_credentials() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let server = MockServer::start().await;
    let canonical_username = "canonical-user";
    let canonical_password = "canonical-secret";
    let index_username = "index-user";
    let index_password = "index-secret";
    let artifact_username = "artifact-user";
    let artifact_password = "artifact-secret";
    let canonical_index_url = format!(
        "http://{canonical_username}:{canonical_password}@{}/canonical",
        server.address()
    );
    let canonical_artifact_url = server.uri();
    let physical_index_url = format!(
        "http://{index_username}:{index_password}@{}/proxy",
        server.address()
    );
    let physical_artifact_url = format!(
        "http://{artifact_username}:{artifact_password}@{}",
        server.address()
    );

    Mock::given(method("GET"))
        .and(path("/proxy/simple/basic-package/"))
        .and(basic_auth(index_username, index_password))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "meta": { "api-version": "1.1" },
                    "name": "basic-package",
                    "files": [advertised_file(
                        WHEEL_FILENAME,
                        &format!("{}/files/{WHEEL_FILENAME}", server.uri()),
                        Some(WHEEL_HASH),
                    )],
                })
                .to_string(),
                "application/vnd.pypi.simple.v1+json",
            ),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/files/{WHEEL_FILENAME}.metadata")))
        .and(basic_auth(artifact_username, artifact_password))
        .respond_with(ResponseTemplate::new(200).set_body_string(WHEEL_METADATA))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/files/{WHEEL_FILENAME}")))
        .and(basic_auth(artifact_username, artifact_password))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(wheel))
        .expect(1)
        .mount(&server)
        .await;
    ProxyConfiguration {
        canonical_index_url,
        canonical_artifact_url,
        physical_index_url,
        physical_artifact_url,
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;

    uv_snapshot!(context.filters(), context.lock().env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let lock = context.read("uv.lock");
    assert!(
        lock.contains(&format!("{}/packages/{WHEEL_FILENAME}", server.uri())),
        "the lock must contain the canonical artifact URL: {lock}",
    );
    assert!(
        lock.contains(&format!("{}/canonical/simple", server.uri())),
        "the lock must contain the credential-free canonical registry URL: {lock}",
    );
    assert!(!lock.contains(&format!("{}/proxy/simple", server.uri())));
    assert!(!lock.contains(&format!("{}/files/", server.uri())));
    assert!(!lock.contains(canonical_username));
    assert!(!lock.contains(canonical_password));
    assert!(!lock.contains(index_username));
    assert!(!lock.contains(index_password));
    assert!(!lock.contains(artifact_username));
    assert!(!lock.contains(artifact_password));

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&server, "/proxy/simple/basic-package/").await?;
    assert_requested_once(&server, &format!("/files/{WHEEL_FILENAME}.metadata")).await?;
    assert_requested_once(&server, &format!("/files/{WHEEL_FILENAME}")).await?;
    let requests = server
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("same-origin proxy should record requests"))?;
    assert!(
        requests.iter().all(|request| {
            request.url.path().starts_with("/proxy/simple/")
                || request.url.path().starts_with("/files/")
        }),
        "canonical same-origin paths unexpectedly received requests: {requests:?}",
    );
    Ok(())
}

#[tokio::test]
async fn proxy_index_locks_mapped_source_and_reuses_offline_cache() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let filename = "source_package-1.0.0.zip";
    let source = self_contained_source().await?;
    let source_hash = sha256(&source);
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "source-package",
        vec![advertised_file(
            filename,
            &format!("{}/files/{filename}", physical_artifacts.uri()),
            Some(&source_hash),
        )],
        1,
    )
    .await;
    mount_artifact(&physical_artifacts, filename, source, 1).await;
    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index.uri(),
        physical_artifact_url: physical_artifacts.uri(),
        dependency: "source-package==1.0.0",
        dependency_metadata: Some(("source-package", "1.0.0")),
    }
    .write(&context)?;

    uv_snapshot!(context.filters(), context.lock().env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let original_lock = context.read("uv.lock");
    assert!(
        original_lock.contains(&format!(
            "{}/packages/{filename}",
            canonical_artifacts.uri()
        )),
        "the source lock must preserve its canonical artifact base: {original_lock}",
    );
    assert!(!original_lock.contains(&physical_index.uri()));
    assert!(!original_lock.contains(&physical_artifacts.uri()));

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + source-package==1.0.0
    ");

    uv_snapshot!(context.filters(), context
        .sync()
        .arg("--offline")
        .arg("--frozen")
        .arg("--reinstall")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ source-package==1.0.0
    ");

    assert_eq!(context.read("uv.lock"), original_lock);
    assert_requested_once(&physical_index, "/simple/source-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{filename}")).await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_installs_existing_locked_artifacts_without_simple_requests() -> Result<()> {
    for kind in [ArtifactKind::Wheel, ArtifactKind::Source] {
        let context = uv_test::test_context!("3.12");
        let artifact = kind.bytes(&context).await?;
        let artifact_hash = sha256(&artifact);
        let canonical_index = MockServer::start().await;
        let canonical_artifacts = MockServer::start().await;
        let physical_index = MockServer::start().await;
        let physical_artifacts = MockServer::start().await;

        let dependency = format!("{}=={}", kind.package(), kind.version());
        ProxyConfiguration {
            canonical_index_url: canonical_index.uri(),
            canonical_artifact_url: canonical_artifacts.uri(),
            physical_index_url: physical_index.uri(),
            physical_artifact_url: physical_artifacts.uri(),
            dependency: &dependency,
            dependency_metadata: None,
        }
        .write(&context)?;
        write_frozen_lock(
            &context,
            &canonical_index,
            kind.package(),
            kind.version(),
            kind.lock_key(),
            &format!("{}/packages/{}", canonical_artifacts.uri(), kind.filename()),
            &artifact_hash,
        )?;
        let original_lock = context.read("uv.lock");
        mount_artifact(&physical_artifacts, kind.filename(), artifact, 1).await;

        let mut command = context.sync();
        command
            .arg("--frozen")
            .env_remove(EnvVars::UV_EXCLUDE_NEWER);
        match kind {
            ArtifactKind::Wheel => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 0 (success)
                ----- stderr -----
                Prepared 1 package in [TIME]
                Installed 1 package in [TIME]
                 + basic-package==0.1.0
                ");
            }
            ArtifactKind::Source => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 0 (success)
                ----- stderr -----
                Prepared 1 package in [TIME]
                Installed 1 package in [TIME]
                 + source-package==1.0.0
                ");
            }
        }

        assert_eq!(context.read("uv.lock"), original_lock);
        assert_requested_once(&physical_artifacts, &format!("/files/{}", kind.filename())).await?;
        assert_no_requests(&physical_index, "physical Simple index").await?;
        assert_no_requests(&canonical_index, "canonical Simple index").await?;
        assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    }

    Ok(())
}

#[tokio::test]
async fn proxy_index_isolates_physical_artifact_cache_after_route_change() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index_a = MockServer::start().await;
    let physical_artifacts_a = MockServer::start().await;
    let physical_index_b = MockServer::start().await;
    let physical_artifacts_b = MockServer::start().await;

    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index_a.uri(),
        physical_artifact_url: physical_artifacts_a.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;
    write_frozen_lock(
        &context,
        &canonical_index,
        "basic-package",
        "0.1.0",
        "wheels",
        &format!("{}/packages/{WHEEL_FILENAME}", canonical_artifacts.uri()),
        WHEEL_HASH,
    )?;
    let original_lock = context.read("uv.lock");
    mount_artifact(&physical_artifacts_a, WHEEL_FILENAME, wheel.clone(), 1).await;

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index_b.uri(),
        physical_artifact_url: physical_artifacts_b.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;
    mount_artifact(&physical_artifacts_b, WHEEL_FILENAME, wheel, 1).await;

    uv_snapshot!(context.filters(), context.sync().arg("--frozen").arg("--reinstall").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Uninstalled 1 package in [TIME]
    Installed 1 package in [TIME]
     ~ basic-package==0.1.0
    ");

    assert_eq!(context.read("uv.lock"), original_lock);
    assert_requested_once(&physical_artifacts_a, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_requested_once(&physical_artifacts_b, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_requests(&physical_index_a, "original physical Simple index").await?;
    assert_no_requests(&physical_index_b, "replacement physical Simple index").await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_invalid_configuration_before_network() -> Result<()> {
    for case in 0..4 {
        let context = uv_test::test_context!("3.12");
        let server = MockServer::start().await;
        let origin = server.uri();
        let indexes = match case {
            0 => formatdoc! {r#"
                [[tool.uv.index]]
                name = "socket"
                url = "{origin}/proxy-a/simple/"
                proxy-for = "pypi"
                "#},
            1 => formatdoc! {r#"
                [[tool.uv.index]]
                name = "canonical"
                url = "{origin}/canonical/simple/"
                default = true

                [[tool.uv.index]]
                name = "socket"
                url = "{origin}/proxy-a/simple/"
                artifact-base-url = "{origin}/proxy-a/files/"
                proxy-for = "canonical"
                "#},
            2 => formatdoc! {r#"
                [[tool.uv.index]]
                name = "socket"
                url = "{origin}/proxy-a/simple/"
                artifact-base-url = "{origin}/proxy-a/files/"
                proxy-for = "missing"
                "#},
            _ => formatdoc! {r#"
                [[tool.uv.index]]
                name = "canonical"
                url = "{origin}/canonical/simple/"
                artifact-base-url = "{origin}/canonical/packages/"
                default = true

                [[tool.uv.index]]
                name = "socket-a"
                url = "{origin}/proxy-a/simple/"
                artifact-base-url = "{origin}/proxy-a/files/"
                proxy-for = "canonical"

                [[tool.uv.index]]
                name = "socket-b"
                url = "{origin}/proxy-b/simple/"
                artifact-base-url = "{origin}/proxy-b/files/"
                proxy-for = "canonical"
                "#},
        };

        context
            .temp_dir
            .child("pyproject.toml")
            .write_str(&formatdoc! {r#"
                [project]
                name = "project"
                version = "0.1.0"
                requires-python = ">=3.12"
                dependencies = ["basic-package==0.1.0"]

                {indexes}
                "#})?;

        let mut command = context.lock();
        command.env_remove(EnvVars::UV_EXCLUDE_NEWER);
        match case {
            0 => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                error: Proxy index `http://[LOCALHOST]/proxy-a/simple/` requires an `artifact-base-url`
                ");
            }
            1 => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                error: Canonical index `http://[LOCALHOST]/canonical/simple/` requires an `artifact-base-url`
                ");
            }
            2 => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                error: The proxy index does not reference a configured package index
                ");
            }
            3 => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                error: More than one proxy index references the package index `http://[LOCALHOST]/canonical/simple/`
                ");
            }
            _ => anyhow::bail!("unsupported proxy configuration case `{case}`"),
        }

        assert!(!context.temp_dir.child("uv.lock").exists());
        assert_no_requests(&server, "canonical and physical index and artifact origins").await?;
    }

    Ok(())
}

#[tokio::test]
async fn proxy_index_pip_compile_pylock_preserves_canonical_artifact_and_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index.uri(),
        physical_artifact_url: physical_artifacts.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: Some(("basic-package", "0.1.0")),
    }
    .write(&context)?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("basic-package==0.1.0")?;

    uv_snapshot!(context.filters(), context
        .pip_compile()
        .arg("requirements.txt")
        .arg("--format")
        .arg("pylock.toml")
        .arg("--no-header")
        .arg("-o")
        .arg("pylock.toml")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @r#"
    exit_code: 0 (success)
    ----- stdout -----
    lock-version = "1.0"
    created-by = "uv"
    requires-python = ">=3.12.[X]"

    [[packages]]
    name = "basic-package"
    version = "0.1.0"
    wheels = [{ url = "http://[LOCALHOST]/packages/basic_package-0.1.0-py3-none-any.whl", hashes = { sha256 = "7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82" } }]

    ----- stderr -----
    Resolved 1 package in [TIME]
    "#);

    let lock = context.read("pylock.toml");
    let lock_document: toml::Value = toml::from_str(&lock)?;
    let package = lock_document
        .get("packages")
        .and_then(toml::Value::as_array)
        .and_then(|packages| {
            packages.iter().find(|package| {
                package.get("name").and_then(toml::Value::as_str) == Some("basic-package")
            })
        })
        .ok_or_else(|| anyhow!("canonical pylock does not contain `basic-package`"))?;
    let wheel = package
        .get("wheels")
        .and_then(toml::Value::as_array)
        .and_then(|wheels| wheels.first())
        .ok_or_else(|| anyhow!("canonical pylock does not contain the selected wheel"))?;
    assert_eq!(
        wheel.get("url").and_then(toml::Value::as_str),
        Some(format!("{}/packages/{WHEEL_FILENAME}", canonical_artifacts.uri()).as_str()),
        "pylock artifacts must use their canonical artifact base",
    );
    assert_eq!(
        wheel
            .get("hashes")
            .and_then(|hashes| hashes.get("sha256"))
            .and_then(toml::Value::as_str),
        Some(WHEEL_HASH),
        "pylock artifacts must retain the supported advertised digest",
    );
    assert!(!lock.contains(&physical_index.uri()));
    assert!(!lock.contains(&physical_artifacts.uri()));
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_pip_compile_pylock_rejects_hashless_selected_artifacts() -> Result<()> {
    for kind in [ArtifactKind::Wheel, ArtifactKind::Source] {
        let context = uv_test::test_context!("3.12");
        let canonical_index = MockServer::start().await;
        let canonical_artifacts = MockServer::start().await;
        let physical_index = MockServer::start().await;
        let physical_artifacts = MockServer::start().await;
        let dependency = format!("{}=={}", kind.package(), kind.version());
        let artifact_url = format!("{}/files/{}", physical_artifacts.uri(), kind.filename());

        mount_simple(
            &physical_index,
            kind.package(),
            vec![kind.advertised_file(&artifact_url, None)],
            1,
        )
        .await;
        Mock::given(method("GET"))
            .and(path(format!("/files/{}", kind.filename())))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(kind.bytes(&context).await?))
            .mount(&physical_artifacts)
            .await;
        ProxyConfiguration {
            canonical_index_url: canonical_index.uri(),
            canonical_artifact_url: canonical_artifacts.uri(),
            physical_index_url: physical_index.uri(),
            physical_artifact_url: physical_artifacts.uri(),
            dependency: &dependency,
            dependency_metadata: Some((kind.package(), kind.version())),
        }
        .write(&context)?;
        context
            .temp_dir
            .child("requirements.txt")
            .write_str(&dependency)?;

        let mut command = context.pip_compile();
        command
            .arg("requirements.txt")
            .arg("--format")
            .arg("pylock.toml")
            .arg("--no-header")
            .arg("-o")
            .arg("pylock.toml")
            .env_remove(EnvVars::UV_EXCLUDE_NEWER);
        match kind {
            ArtifactKind::Wheel => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                Resolved 1 package in [TIME]
                error: Cannot lock `basic_package-0.1.0-py3-none-any.whl` for `basic-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported advertised digest
                ");
            }
            ArtifactKind::Source => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                Resolved 1 package in [TIME]
                error: Cannot lock `source_package-1.0.0.zip` for `source-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported advertised digest
                ");
            }
        }

        assert!(!context.temp_dir.child("pylock.toml").exists());
        assert_requested_once(&physical_index, &format!("/simple/{}/", kind.package())).await?;
        assert_no_requests(&canonical_index, "canonical Simple index").await?;
        assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    }

    Ok(())
}

#[tokio::test]
async fn proxy_index_pip_installs_hashless_live_artifact() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
            None,
        )],
        1,
    )
    .await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index.uri(),
        physical_artifact_url: physical_artifacts.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;
    context
        .temp_dir
        .child("requirements.txt")
        .write_str("basic-package==0.1.0")?;

    uv_snapshot!(context.filters(), context.pip_sync().arg("requirements.txt").env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 1 package in [TIME]
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_hashless_selected_artifacts() -> Result<()> {
    for kind in [ArtifactKind::Wheel, ArtifactKind::Source] {
        let context = uv_test::test_context!("3.12");
        let canonical_index = MockServer::start().await;
        let canonical_artifacts = MockServer::start().await;
        let physical_index = MockServer::start().await;
        let physical_artifacts = MockServer::start().await;
        let artifact_url = format!("{}/files/{}", physical_artifacts.uri(), kind.filename());

        mount_simple(
            &physical_index,
            kind.package(),
            vec![kind.advertised_file(&artifact_url, None)],
            1,
        )
        .await;
        let dependency = format!("{}=={}", kind.package(), kind.version());
        ProxyConfiguration {
            canonical_index_url: canonical_index.uri(),
            canonical_artifact_url: canonical_artifacts.uri(),
            physical_index_url: physical_index.uri(),
            physical_artifact_url: physical_artifacts.uri(),
            dependency: &dependency,
            dependency_metadata: Some((kind.package(), kind.version())),
        }
        .write(&context)?;

        let mut command = context.lock();
        command.env_remove(EnvVars::UV_EXCLUDE_NEWER);
        match kind {
            ArtifactKind::Wheel => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                Resolved 2 packages in [TIME]
                error: Cannot lock `basic_package-0.1.0-py3-none-any.whl` for `basic-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported advertised digest
                ");
            }
            ArtifactKind::Source => {
                uv_snapshot!(context.filters(), command, @r"
                exit_code: 2 (failure)
                ----- stderr -----
                Resolved 2 packages in [TIME]
                error: Cannot lock `source_package-1.0.0.zip` for `source-package` from proxy index `http://[LOCALHOST]/simple/` because it has no supported advertised digest
                ");
            }
        }

        assert!(!context.temp_dir.child("uv.lock").exists());
        assert_requested_once(&physical_index, &format!("/simple/{}/", kind.package())).await?;
        assert_no_requests(&physical_artifacts, "physical artifact origin").await?;
        assert_no_requests(&canonical_index, "canonical Simple index").await?;
        assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    }

    Ok(())
}

#[tokio::test]
async fn proxy_index_fetches_plain_wheel_when_compressed_alternative_is_advertised() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/simple/basic-package/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                json!({
                    "meta": { "api-version": "1.1" },
                    "name": "basic-package",
                    "files": [{
                        "filename": WHEEL_FILENAME,
                        "url": format!("{}/files/{WHEEL_FILENAME}", physical_artifacts.uri()),
                        "hashes": { "sha256": WHEEL_HASH },
                        "zstd": {
                            "hashes": {},
                            "size": 786,
                        },
                    }],
                })
                .to_string(),
                "application/vnd.pyx.simple.v1+json",
            ),
        )
        .expect(1)
        .mount(&physical_index)
        .await;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;
    context
        .temp_dir
        .child("pyproject.toml")
        .write_str(&formatdoc! {r#"
            [project]
            name = "project"
            version = "0.1.0"
            requires-python = ">=3.12"
            dependencies = ["basic-package==0.1.0"]

            [[tool.uv.index]]
            name = "canonical"
            url = "{}/simple/"
            artifact-base-url = "{}/packages/"
            hash-algorithm = "sha256"
            default = true

            [[tool.uv.index]]
            name = "socket"
            url = "{}/simple/"
            artifact-base-url = "{}/files/"
            proxy-for = "canonical"

            [[tool.uv.dependency-metadata]]
            name = "basic-package"
            version = "0.1.0"
            requires-dist = []
            "#,
            canonical_index.uri(),
            canonical_artifacts.uri(),
            physical_index.uri(),
            physical_artifacts.uri(),
        })?;

    uv_snapshot!(context.filters(), context
        .lock()
        .arg("--preview-features")
        .arg("index-hash-algorithm")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Resolved 2 packages in [TIME]
    ");

    let lock = context.read("uv.lock");
    assert!(
        lock.contains(&format!(
            "{}/packages/{WHEEL_FILENAME}",
            canonical_artifacts.uri()
        )),
        "the lock must retain the canonical plain wheel URL: {lock}",
    );
    assert!(lock.contains(WHEEL_HASH));
    assert!(
        !lock.contains("zstd"),
        "the lock must not retain the proxy's unused compressed wheel: {lock}",
    );

    uv_snapshot!(context.filters(), context
        .sync()
        .arg("--frozen")
        .arg("--preview-features")
        .arg("index-hash-algorithm")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @"
    exit_code: 0 (success)
    ----- stderr -----
    Prepared 1 package in [TIME]
    Installed 1 package in [TIME]
     + basic-package==0.1.0
    ");

    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    let requests = physical_artifacts
        .received_requests()
        .await
        .ok_or_else(|| anyhow!("physical artifact origin should record requests"))?;
    let compressed_path = format!("/files/{WHEEL_FILENAME}.tar.zst");
    assert!(
        requests
            .iter()
            .all(|request| request.url.path() != compressed_path),
        "proxy should not request the optional compressed wheel: {requests:?}",
    );
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_unmapped_artifact_without_origin_fallback() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;
    let unmapped_artifacts = MockServer::start().await;

    mount_simple(
        &physical_index,
        "basic-package",
        vec![advertised_file(
            WHEEL_FILENAME,
            &format!("{}/files/{WHEEL_FILENAME}", unmapped_artifacts.uri()),
            Some(WHEEL_HASH),
        )],
        1,
    )
    .await;
    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index.uri(),
        physical_artifact_url: physical_artifacts.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;

    uv_snapshot!(context.filters(), context
        .lock()
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @r"
    exit_code: 2 (failure)
    ----- stderr -----
    error: No proxy artifact URL mapping matches `http://[LOCALHOST]/files/basic_package-0.1.0-py3-none-any.whl`
    ");

    assert!(!context.temp_dir.child("uv.lock").exists());
    assert_requested_once(&physical_index, "/simple/basic-package/").await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    assert_no_requests(&physical_artifacts, "configured physical artifact origin").await?;
    assert_no_requests(&unmapped_artifacts, "unmapped physical artifact origin").await?;
    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_and_does_not_cache_incorrect_advertised_artifacts() -> Result<()> {
    for kind in [ArtifactKind::Wheel, ArtifactKind::Source] {
        let context = uv_test::test_context!("3.12");
        let advertised = kind.bytes(&context).await?;
        let advertised_hash = sha256(&advertised);
        let mut served = advertised;
        served.push(0);
        let served_hash = sha256(&served);
        let canonical_index = MockServer::start().await;
        let canonical_artifacts = MockServer::start().await;
        let physical_index = MockServer::start().await;
        let physical_artifacts = MockServer::start().await;
        let dependency = format!("{}=={}", kind.package(), kind.version());
        let artifact_url = format!("{}/files/{}", physical_artifacts.uri(), kind.filename());

        mount_simple(
            &physical_index,
            kind.package(),
            vec![kind.advertised_file(&artifact_url, Some(&advertised_hash))],
            1,
        )
        .await;
        mount_artifact(&physical_artifacts, kind.filename(), served, 2).await;
        ProxyConfiguration {
            canonical_index_url: canonical_index.uri(),
            canonical_artifact_url: canonical_artifacts.uri(),
            physical_index_url: physical_index.uri(),
            physical_artifact_url: physical_artifacts.uri(),
            dependency: &dependency,
            dependency_metadata: Some((kind.package(), kind.version())),
        }
        .write(&context)?;

        allow_duplicates! {
            uv_snapshot!(context.filters(), context
                .lock()
                .env_remove(EnvVars::UV_EXCLUDE_NEWER), @r"
            exit_code: 0 (success)
            ----- stderr -----
            Resolved 2 packages in [TIME]
            ");
        }
        let original_lock = context.read("uv.lock");

        let mut filters = context.filters();
        filters.push((advertised_hash.as_str(), "[ADVERTISED_HASH]"));
        filters.push((served_hash.as_str(), "[SERVED_HASH]"));

        for _ in 0..2 {
            let mut command = context.sync();
            command
                .arg("--frozen")
                .env_remove(EnvVars::UV_EXCLUDE_NEWER);

            allow_duplicates! {
                match kind {
                    ArtifactKind::Wheel => {
                        uv_snapshot!(filters, command, @r"
                        exit_code: 1 (failure)
                        ----- stderr -----
                          × Failed to download `basic-package==0.1.0`
                          ╰─▶ Hash mismatch for `basic-package==0.1.0`

                              Expected:
                                sha256:[ADVERTISED_HASH]

                              Computed:
                                sha256:[SERVED_HASH]

                        hint: `basic-package` (v0.1.0) was included because `project` (v0.1.0) depends on `basic-package`
                        ");
                    }
                    ArtifactKind::Source => {
                        uv_snapshot!(filters, command, @r"
                        exit_code: 1 (failure)
                        ----- stderr -----
                          × Failed to download and build `source-package==1.0.0`
                          ╰─▶ Hash mismatch for `source-package==1.0.0`

                              Expected:
                                sha256:[ADVERTISED_HASH]

                              Computed:
                                sha256:[SERVED_HASH]

                        hint: `source-package` (v1.0.0) was included because `project` (v0.1.0) depends on `source-package`
                        ");
                    }
                }
            }
        }

        let requests = physical_artifacts
            .received_requests()
            .await
            .ok_or_else(|| anyhow!("physical artifact origin should record requests"))?;
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == format!("/files/{}", kind.filename()))
                .count(),
            2,
            "an artifact with an incorrect advertised digest must not enter the cache",
        );
        assert_eq!(context.read("uv.lock"), original_lock);
        assert_requested_once(&physical_index, &format!("/simple/{}/", kind.package())).await?;
        assert_no_requests(&canonical_index, "canonical Simple index").await?;
        assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    }

    Ok(())
}

#[tokio::test]
async fn proxy_index_rejects_locked_wheel_with_mismatched_hash() -> Result<()> {
    let context = uv_test::test_context!("3.12");
    let wheel = fixture(&context, WHEEL_FILENAME)?;
    let expected_hash = "0000000000000000000000000000000000000000000000000000000000000000";
    let canonical_index = MockServer::start().await;
    let canonical_artifacts = MockServer::start().await;
    let physical_index = MockServer::start().await;
    let physical_artifacts = MockServer::start().await;

    ProxyConfiguration {
        canonical_index_url: canonical_index.uri(),
        canonical_artifact_url: canonical_artifacts.uri(),
        physical_index_url: physical_index.uri(),
        physical_artifact_url: physical_artifacts.uri(),
        dependency: "basic-package==0.1.0",
        dependency_metadata: None,
    }
    .write(&context)?;
    write_frozen_lock(
        &context,
        &canonical_index,
        "basic-package",
        "0.1.0",
        "wheels",
        &format!("{}/packages/{WHEEL_FILENAME}", canonical_artifacts.uri()),
        expected_hash,
    )?;
    mount_artifact(&physical_artifacts, WHEEL_FILENAME, wheel, 1).await;

    uv_snapshot!(context.filters(), context
        .sync()
        .arg("--frozen")
        .env_remove(EnvVars::UV_EXCLUDE_NEWER), @r"
    exit_code: 1 (failure)
    ----- stderr -----
      × Failed to download `basic-package==0.1.0`
      ╰─▶ Hash mismatch for `basic-package==0.1.0`

          Expected:
            sha256:0000000000000000000000000000000000000000000000000000000000000000

          Computed:
            sha256:7b6229db79b5800e4e98a351b5628c1c8a944533a2d428aeeaa7275a30d4ea82

    hint: `basic-package` (v0.1.0) was included because `project` (v0.1.0) depends on `basic-package`
    ");

    assert_requested_once(&physical_artifacts, &format!("/files/{WHEEL_FILENAME}")).await?;
    assert_no_requests(&physical_index, "physical Simple index").await?;
    assert_no_requests(&canonical_index, "canonical Simple index").await?;
    assert_no_requests(&canonical_artifacts, "canonical artifact origin").await?;
    Ok(())
}
