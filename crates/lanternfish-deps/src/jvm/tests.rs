//! Fixture tests for the JVM parser group: small inline repos, one per
//! construct family, plus robustness checks and an ignored T0 run.

mod loops;

use super::*;
use crate::model::{BuildSystem, Confidence, ModuleRole, SnapshotId};

mod applied;
mod bare;
mod blocks;
mod broken;
mod conditions;
mod coords;
mod found;
mod holders;
mod later;
mod limits;
mod publications;
mod said;

fn snap(repo: &str) -> SnapshotId {
    SnapshotId {
        repo_id: repo.into(),
        ref_name: "refs/heads/main".into(),
        commit: "c".into(),
    }
}

fn files(spec: &[(&str, &str)]) -> Vec<SourceFile> {
    spec.iter()
        .enumerate()
        .map(|(i, (p, c))| SourceFile {
            path: (*p).into(),
            blob_oid: format!("{i:040}"),
            kind: if p.ends_with(".lockfile") {
                FileKind::Lockfile
            } else {
                FileKind::Manifest
            },
            bytes: c.as_bytes().to_vec(),
        })
        .collect()
}

fn run_with(parser: &dyn EcosystemParser, repo: &str, spec: &[(&str, &str)]) -> ParseOutput {
    let fs = files(spec);
    let s = snap(repo);
    parser.parse(&ParseInput {
        snapshot: &s,
        files: &fs,
        unread: &[],
        gitlinks: &[],
        symlinks: &[],
        superproject_url: "",
        limits: &Limits::DEFAULT,
    })
}

fn run(spec: &[(&str, &str)]) -> ParseOutput {
    run_with(&JvmParser, "example.com/r", spec)
}

fn module(out: &ParseOutput, manifest: &str) -> ModuleIdx {
    let i = out
        .modules
        .iter()
        .position(|m| m.manifest_path == manifest)
        .unwrap_or_else(|| panic!("no module for {manifest}: {:#?}", out.modules));
    ModuleIdx(i as u32)
}

fn deps<'a>(out: &'a ParseOutput, manifest: &str, coord: &str) -> Vec<&'a Dependency> {
    let m = module(out, manifest);
    out.dependencies
        .iter()
        .filter(|d| d.module == m && d.coordinate.name == coord)
        .collect()
}

fn one<'a>(out: &'a ParseOutput, manifest: &str, coord: &str) -> &'a Dependency {
    let ds = deps(out, manifest, coord);
    assert_eq!(
        ds.len(),
        1,
        "{manifest} -> {coord}: {ds:#?}\nall: {:#?}",
        out.dependencies
    );
    ds[0]
}

fn pubs(out: &ParseOutput) -> Vec<(String, Option<String>, Confidence)> {
    let mut v: Vec<_> = out
        .publications
        .iter()
        .map(|p| (p.coordinate.name.clone(), p.version.clone(), p.confidence))
        .collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

fn raw(d: &Dependency) -> Option<&str> {
    d.constraint.as_ref().map(|c| c.raw.as_str())
}

fn has_diag(out: &ParseOutput, code: DiagCode, needle: &str) -> bool {
    out.diagnostics
        .iter()
        .any(|d| d.code == code && d.message.contains(needle))
}

/// Parse every byte-prefix of every fixture file, plus a non-UTF-8 copy:
/// the parser must never panic.
fn assert_robust(spec: &[(&str, &str)]) {
    for (k, (path, content)) in spec.iter().enumerate() {
        let mut ends: Vec<usize> = (0..=content.len()).collect();
        if ends.len() > 600 {
            ends = (0..=content.len())
                .step_by(content.len() / 300 + 1)
                .collect();
            ends.push(content.len());
        }
        for i in ends {
            let Some(prefix) = content.get(..i) else {
                continue;
            };
            let mut s: Vec<(&str, &str)> = spec.to_vec();
            s[k] = (path, prefix);
            let _ = run(&s);
        }
        let mut fs = files(spec);
        fs[k].bytes.extend_from_slice(b"\xff\xfe");
        let sn = snap("x");
        let out = JvmParser.parse(&ParseInput {
            snapshot: &sn,
            files: &fs,
            unread: &[],
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "",
            limits: &Limits::DEFAULT,
        });
        assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::NotUtf8));
    }
}

#[test]
fn detects_maven_and_gradle_files() {
    let paths = [
        "pom.xml",
        "core/pom.xml",
        "settings.gradle.kts",
        "lib/build.gradle",
        "gradle/libs.versions.toml",
        "gradle.properties",
        "junit-bom/junit-bom.gradle.kts",
        "build-logic/src/main/kotlin/x.conventions.gradle.kts",
        "app/gradle.lockfile",
        "src/main/java/Pom.java",
        "README.md",
        "go.mod",
    ];
    let got: Vec<_> = JvmParser.detect(&paths).into_iter().collect();
    let names: Vec<&str> = got.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        names,
        [
            "pom.xml",
            "core/pom.xml",
            "settings.gradle.kts",
            "lib/build.gradle",
            "gradle/libs.versions.toml",
            "gradle.properties",
            "junit-bom/junit-bom.gradle.kts",
            "build-logic/src/main/kotlin/x.conventions.gradle.kts",
            "app/gradle.lockfile",
        ]
    );
    assert_eq!(got.last().map(|r| r.kind), Some(FileKind::Lockfile));
}

#[test]
fn version_constraints_classify_dynamic_and_ranges() {
    let ok = |s: &str| version_constraint(s).0.parsed;
    assert!(ok("1.2.3"));
    assert!(ok("5.0.0-alpha.1"));
    assert!(ok("[1.0,2.0)"));
    assert!(ok("[1.0]"));
    assert!(ok("(,1.0],[1.2,)"));
    assert!(ok("[1,2["));
    assert!(!ok("1.+"));
    assert!(!ok("latest.release"));
    assert!(!ok("${x}"));
    assert!(!ok("[1.0"));
    assert!(!ok(""));
    assert!(version_constraint("1.+").1.unwrap().contains("dynamic"));
}

// ------------------------------------------------------------------ Maven

const ROOT_POM: &str = r#"<?xml version="1.0"?>
<project xmlns="http://maven.apache.org/POM/4.0.0">
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.apache</groupId>
    <artifactId>apache-parent</artifactId>
    <version>33</version>
  </parent>
  <groupId>org.example</groupId>
  <artifactId>example-parent</artifactId>
  <version>${revision}</version>
  <packaging>pom</packaging>
  <properties>
    <revision>2.1.0</revision>
    <guava.version>33.0-jre</guava.version>
    <lib.group>com.lib</lib.group>
  </properties>
  <modules>
    <module>core</module>
    <module>bom</module>
    <module>app/pom.xml</module>
  </modules>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>com.google.guava</groupId>
        <artifactId>guava</artifactId>
        <version>${guava.version}</version>
      </dependency>
      <dependency>
        <groupId>org.junit</groupId>
        <artifactId>junit-bom</artifactId>
        <version>5.10.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
      <dependency>
        <groupId>org.example</groupId>
        <artifactId>example-bom</artifactId>
        <version>${project.version}</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <build>
    <plugins>
      <plugin>
        <artifactId>maven-compiler-plugin</artifactId>
        <version>3.11.0</version>
      </plugin>
    </plugins>
  </build>
</project>
"#;

const CORE_POM: &str = r#"<project>
  <parent>
    <groupId>org.example</groupId>
    <artifactId>example-parent</artifactId>
    <version>2.1.0</version>
  </parent>
  <artifactId>example-core</artifactId>
  <dependencies>
    <dependency>
      <groupId>com.google.guava</groupId>
      <artifactId>guava</artifactId>
    </dependency>
    <dependency>
      <groupId>${lib.group}</groupId>
      <artifactId>lib</artifactId>
      <version>[1.0,2.0)</version>
      <scope>provided</scope>
    </dependency>
    <dependency>
      <groupId>org.slf4j</groupId>
      <artifactId>slf4j-api</artifactId>
      <version>2.0.9</version>
      <optional>true</optional>
    </dependency>
    <dependency>
      <groupId>org.slf4j</groupId>
      <artifactId>slf4j-simple</artifactId>
      <version>2.0.9</version>
      <scope>runtime</scope>
    </dependency>
    <dependency>
      <groupId>org.example</groupId>
      <artifactId>shaded</artifactId>
    </dependency>
    <dependency>
      <groupId>${undefined.group}</groupId>
      <artifactId>mystery</artifactId>
      <version>1</version>
    </dependency>
  </dependencies>
</project>
"#;

const BOM_POM: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.example</groupId>
  <artifactId>example-bom</artifactId>
  <version>2.1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.example</groupId>
        <artifactId>shaded</artifactId>
        <version>9.9</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const APP_POM: &str = r#"<project>
  <parent>
    <groupId>org.example</groupId>
    <artifactId>example-parent</artifactId>
    <version>2.1.0</version>
  </parent>
  <artifactId>example-app</artifactId>
  <dependencies>
    <dependency>
      <groupId>${project.groupId}</groupId>
      <artifactId>example-core</artifactId>
      <version>${project.version}</version>
    </dependency>
    <dependency>
      <groupId>org.junit.jupiter</groupId>
      <artifactId>junit-jupiter</artifactId>
      <scope>test</scope>
    </dependency>
  </dependencies>
</project>
"#;

const IT_POM: &str = r#"<project>
  <groupId>org.example.its</groupId>
  <artifactId>it-fixture</artifactId>
  <version>1</version>
</project>
"#;

fn maven_repo() -> Vec<(&'static str, &'static str)> {
    vec![
        ("pom.xml", ROOT_POM),
        ("core/pom.xml", CORE_POM),
        ("bom/pom.xml", BOM_POM),
        ("app/pom.xml", APP_POM),
        ("core/src/it/basic/pom.xml", IT_POM),
    ]
}

#[test]
fn maven_modules_parents_and_publications() {
    let out = run(&maven_repo());
    assert_eq!(out.modules.len(), 5);
    assert!(
        out.modules
            .iter()
            .all(|m| m.build_system == BuildSystem::Maven && m.ecosystem == Ecosystem::Maven)
    );
    let root = module(&out, "pom.xml");
    for child in ["core/pom.xml", "bom/pom.xml", "app/pom.xml"] {
        let m = &out.modules[module(&out, child).0 as usize];
        assert_eq!(m.parent, Some(root), "{child}");
    }
    let it = &out.modules[module(&out, "core/src/it/basic/pom.xml").0 as usize];
    assert_eq!(it.role, ModuleRole::Fixture);
    assert_eq!(it.parent, None);

    assert_eq!(
        pubs(&out),
        [
            (
                "org.example:example-app".into(),
                Some("2.1.0".into()),
                Confidence::Inferred
            ),
            (
                "org.example:example-bom".into(),
                Some("2.1.0".into()),
                Confidence::Exact
            ),
            (
                "org.example:example-core".into(),
                Some("2.1.0".into()),
                Confidence::Inferred
            ),
            (
                "org.example:example-parent".into(),
                Some("2.1.0".into()),
                Confidence::Exact
            ),
        ],
        "the src/it fixture must not publish"
    );
}

#[test]
fn maven_interpolation_management_scopes_and_internal_links() {
    let out = run(&maven_repo());
    let core = module(&out, "core/pom.xml");

    // dependencyManagement version, interpolated from the parent.
    let guava = one(&out, "core/pom.xml", "com.google.guava:guava");
    assert_eq!(guava.source, DepSource::BomManaged);
    assert_eq!(raw(guava), Some("33.0-jre"));
    assert_eq!(guava.scope, Scope::Compile);
    assert_eq!(guava.target, Resolution::Pending);
    assert_eq!(guava.provenance.line, Some(11));

    // Version from an in-repo imported BOM.
    let shaded = one(&out, "core/pom.xml", "org.example:shaded");
    assert_eq!(shaded.source, DepSource::BomManaged);
    assert_eq!(raw(shaded), Some("9.9"));

    // Property in groupId from the parent. The parent above that is not here and
    // can declare the same package, so the version is not certain.
    let lib = one(&out, "core/pom.xml", "com.lib:lib");
    assert_eq!(lib.raw_name, "${lib.group}:lib");
    assert_eq!(lib.scope, Scope::Provided);
    assert_eq!(
        lib.constraint,
        Some(Constraint {
            raw: "[1.0,2.0)".into(),
            parsed: false
        })
    );
    assert_eq!(
        one(&out, "core/pom.xml", "org.slf4j:slf4j-api").scope,
        Scope::Optional
    );
    assert_eq!(
        one(&out, "core/pom.xml", "org.slf4j:slf4j-simple").scope,
        Scope::Runtime
    );

    // Unknown property in the coordinate: unresolved, with the reason.
    let mystery = deps(&out, "core/pom.xml", "${undefined.group}:mystery");
    assert_eq!(mystery.len(), 1);
    match &mystery[0].target {
        Resolution::Unresolved { reason } => {
            assert!(reason.contains("${undefined.group}"), "{reason}");
            assert!(reason.contains("org.apache:apache-parent:33"), "{reason}");
        }
        t => panic!("{t:?}"),
    }

    // Sibling module: internal, with ${project.*} built-ins.
    let app_core = one(&out, "app/pom.xml", "org.example:example-core");
    assert_eq!(
        app_core.target,
        Resolution::InternalResolved { module: core }
    );
    assert_eq!(raw(app_core), Some("2.1.0"));
    let junit = one(&out, "app/pom.xml", "org.junit.jupiter:junit-jupiter");
    assert_eq!(junit.scope, Scope::Test);
    assert_eq!(junit.constraint, None, "managed by an external BOM");

    // Parent edges: internal for children, pending for the external one.
    let parent_edge = one(&out, "core/pom.xml", "org.example:example-parent");
    assert_eq!(parent_edge.scope, Scope::Import);
    assert_eq!(
        parent_edge.target,
        Resolution::InternalResolved {
            module: module(&out, "pom.xml")
        }
    );
    let ext = one(&out, "pom.xml", "org.apache:apache-parent");
    assert_eq!(ext.target, Resolution::Pending);
    assert!(has_diag(
        &out,
        DiagCode::ExternalParent,
        "org.apache:apache-parent:33"
    ));

    // BOM imports are Import edges; build plugins are Build edges.
    let bom = one(&out, "pom.xml", "org.junit:junit-bom");
    assert_eq!((bom.scope, raw(bom)), (Scope::Import, Some("5.10.0")));
    let own_bom = one(&out, "pom.xml", "org.example:example-bom");
    assert_eq!(
        own_bom.target,
        Resolution::InternalResolved {
            module: module(&out, "bom/pom.xml")
        }
    );
    let plugin = one(
        &out,
        "pom.xml",
        "org.apache.maven.plugins:maven-compiler-plugin",
    );
    assert_eq!(plugin.scope, Scope::BuildPlugin);
}

/// spring-petclinic shape: a checkstyle plugin whose own `<dependencies>`
/// pull in checkstyle and nohttp. They are the build's tooling, not the
/// artifact's classpath.
const PLUGIN_DEPS_POM: &str = r#"<project>
  <groupId>org.example</groupId>
  <artifactId>app</artifactId>
  <version>1.0</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>io.spring.nohttp</groupId>
        <artifactId>nohttp-checkstyle</artifactId>
        <version>9.9.9</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <build>
    <plugins>
      <plugin>
        <groupId>org.apache.maven.plugins</groupId>
        <artifactId>maven-checkstyle-plugin</artifactId>
        <version>3.6.0</version>
        <dependencies>
          <dependency>
            <groupId>com.puppycrawl.tools</groupId>
            <artifactId>checkstyle</artifactId>
            <version>10.26.1</version>
          </dependency>
          <dependency>
            <groupId>io.spring.nohttp</groupId>
            <artifactId>nohttp-checkstyle</artifactId>
          </dependency>
          <dependency>
            <artifactId>no-group</artifactId>
          </dependency>
        </dependencies>
      </plugin>
    </plugins>
  </build>
  <profiles>
    <profile>
      <build>
        <plugins>
          <plugin>
            <artifactId>maven-enforcer-plugin</artifactId>
            <dependencies>
              <dependency>
                <groupId>org.codehaus.mojo</groupId>
                <artifactId>extra-enforcer-rules</artifactId>
                <version>1.8.0</version>
              </dependency>
            </dependencies>
          </plugin>
        </plugins>
      </build>
    </profile>
  </profiles>
</project>
"#;

#[test]
fn maven_plugin_dependencies_are_build_plugin_edges() {
    let out = run(&[("pom.xml", PLUGIN_DEPS_POM)]);
    let plugin = one(
        &out,
        "pom.xml",
        "org.apache.maven.plugins:maven-checkstyle-plugin",
    );
    assert_eq!(
        (plugin.scope, raw(plugin)),
        (Scope::BuildPlugin, Some("3.6.0"))
    );
    let cs = one(&out, "pom.xml", "com.puppycrawl.tools:checkstyle");
    assert_eq!((cs.scope, raw(cs)), (Scope::BuildPlugin, Some("10.26.1")));
    assert_eq!(cs.provenance.line, Some(23));
    // `dependencyManagement` does not reach a plugin's classpath.
    let nohttp = one(&out, "pom.xml", "io.spring.nohttp:nohttp-checkstyle");
    assert_eq!((nohttp.scope, raw(nohttp)), (Scope::BuildPlugin, None));
    assert_eq!(nohttp.source, DepSource::Declared);
    // Profiles count; a plugin dependency gets no default group.
    let rules = one(&out, "pom.xml", "org.codehaus.mojo:extra-enforcer-rules");
    assert_eq!(rules.scope, Scope::BuildPlugin);
    assert!(
        out.dependencies
            .iter()
            .all(|d| !d.coordinate.name.ends_with(":no-group"))
    );
    assert!(has_diag(
        &out,
        DiagCode::ParseError,
        "dependency without groupId or artifactId"
    ));
    assert_robust(&[("pom.xml", PLUGIN_DEPS_POM)]);
}

const REPORTING_POM: &str = r#"<project>
  <groupId>org.example</groupId>
  <artifactId>lib</artifactId>
  <version>1.0</version>
  <reporting>
    <plugins>
      <plugin>
        <artifactId>maven-pmd-plugin</artifactId>
        <version>3.27.0</version>
      </plugin>
      <plugin>
        <groupId>org.codehaus.mojo</groupId>
        <artifactId>taglist-maven-plugin</artifactId>
      </plugin>
    </plugins>
  </reporting>
  <profiles>
    <profile>
      <reporting>
        <plugins>
          <plugin>
            <groupId>com.github.spotbugs</groupId>
            <artifactId>spotbugs-maven-plugin</artifactId>
          </plugin>
        </plugins>
      </reporting>
    </profile>
  </profiles>
</project>
"#;

#[test]
fn maven_reporting_plugins_are_build_plugin_edges() {
    let out = run(&[("pom.xml", REPORTING_POM)]);
    let pmd = one(&out, "pom.xml", "org.apache.maven.plugins:maven-pmd-plugin");
    assert_eq!((pmd.scope, raw(pmd)), (Scope::BuildPlugin, Some("3.27.0")));
    assert_eq!(pmd.provenance.line, Some(8));
    let taglist = one(&out, "pom.xml", "org.codehaus.mojo:taglist-maven-plugin");
    assert_eq!(
        (taglist.scope, taglist.provenance.line),
        (Scope::BuildPlugin, Some(13))
    );
    // Profiles count too.
    let spotbugs = one(&out, "pom.xml", "com.github.spotbugs:spotbugs-maven-plugin");
    assert_eq!(
        (spotbugs.scope, spotbugs.provenance.line),
        (Scope::BuildPlugin, Some(23))
    );
    // A reporting plugin is not a publishing signal.
    assert_eq!(out.dependencies.len(), 3);
    assert_robust(&[("pom.xml", REPORTING_POM)]);
}

#[test]
fn maven_property_cycles_hit_the_depth_cap() {
    let pom = r#"<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>
<properties><a>${b}</a><b>${a}</b></properties>
<dependencies><dependency><groupId>x</groupId><artifactId>y</artifactId><version>${a}</version></dependency></dependencies>
</project>"#;
    let out = run(&[("pom.xml", pom)]);
    assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
    let d = one(&out, "pom.xml", "x:y");
    assert!(!d.constraint.as_ref().unwrap().parsed);
}

#[test]
fn maven_parent_cycles_and_bad_xml_are_bounded() {
    let a = r#"<project><parent><groupId>g</groupId><artifactId>b</artifactId><version>1</version><relativePath>../b/pom.xml</relativePath></parent><artifactId>a</artifactId></project>"#;
    let b = r#"<project><parent><groupId>g</groupId><artifactId>a</artifactId><version>1</version><relativePath>../a/pom.xml</relativePath></parent><artifactId>b</artifactId></project>"#;
    let out = run(&[
        ("a/pom.xml", a),
        ("b/pom.xml", b),
        ("c/pom.xml", "<project><x></project>"),
    ]);
    assert_eq!(out.modules.len(), 2);
    assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
    assert!(
        out.diagnostics
            .iter()
            .any(|d| d.code == DiagCode::ParseError && d.provenance.path == "c/pom.xml")
    );
}

#[test]
fn maven_parent_from_another_corpus_repo() {
    let parent = r#"<project>
  <groupId>org.shared</groupId><artifactId>shared-parent</artifactId><version>7</version>
  <packaging>pom</packaging>
  <properties><commons.group>org.apache.commons</commons.group><lang.version>3.14.0</lang.version></properties>
  <dependencyManagement><dependencies>
    <dependency><groupId>org.apache.commons</groupId><artifactId>commons-lang3</artifactId><version>${lang.version}</version></dependency>
  </dependencies></dependencyManagement>
</project>"#;
    let child = r#"<project>
  <parent><groupId>org.shared</groupId><artifactId>shared-parent</artifactId><version>7</version></parent>
  <artifactId>user</artifactId>
  <dependencies>
    <dependency><groupId>${commons.group}</groupId><artifactId>commons-lang3</artifactId></dependency>
  </dependencies>
</project>"#;

    // Without the index: external parent, unresolved coordinate.
    let alone = run_with(&JvmParser, "example.com/user", &[("pom.xml", child)]);
    let d = one(&alone, "pom.xml", "${commons.group}:commons-lang3");
    assert!(
        matches!(&d.target, Resolution::Unresolved { reason } if reason.contains("outside the repo"))
    );
    assert!(
        alone
            .publications
            .iter()
            .any(|p| p.coordinate.name == "org.shared:user")
    );

    // With the index: inherited property and managed version.
    let mut index = PomIndex::new();
    let pf = files(&[("pom.xml", parent)]);
    index.add_snapshot(&snap("example.com/shared"), &pf, &Limits::DEFAULT);
    assert_eq!(index.len(), 1);
    let corpus = JvmCorpusParser::new(Arc::new(index.clone()));
    let out = run_with(&corpus, "example.com/user", &[("pom.xml", child)]);
    let d = one(&out, "pom.xml", "org.apache.commons:commons-lang3");
    assert_eq!(d.source, DepSource::BomManaged);
    assert_eq!(raw(d), Some("3.14.0"));
    assert_eq!(d.target, Resolution::Pending);
    assert!(has_diag(
        &out,
        DiagCode::ExternalParent,
        "example.com/shared"
    ));

    // Two repos publishing the parent: ambiguous, not inherited.
    index.add_snapshot(&snap("example.com/fork"), &pf, &Limits::DEFAULT);
    let corpus = JvmCorpusParser::new(Arc::new(index));
    let out = run_with(&corpus, "example.com/user", &[("pom.xml", child)]);
    assert!(has_diag(
        &out,
        DiagCode::ExternalParent,
        "several corpus repos"
    ));
}

#[test]
fn maven_fixtures_never_panic() {
    assert_robust(&maven_repo());
}

// ------------------------------------------------------------------ Gradle (Groovy)

const G_SETTINGS: &str = r#"
rootProject.name = 'demo-root'
include ':lib', ':app'
include ':tests:it'
includeBuild 'build-logic'
"#;

const G_PROPS: &str = "GROUP=com.demo\nVERSION_NAME=1.4.0\nokioVersion=3.9.0\n";

const G_CATALOG: &str = r#"
[versions]
okhttp = "4.12.0"
junit = { strictly = "[5.9,6.0[", prefer = "5.10.1" }

[libraries]
okhttp = { module = "com.squareup.okhttp3:okhttp", version.ref = "okhttp" }
okhttp-bom = { group = "com.squareup.okhttp3", name = "okhttp-bom", version.ref = "okhttp" }
junit-api = { module = "org.junit.jupiter:junit-jupiter-api", version.ref = "junit" }
junit-engine = "org.junit.jupiter:junit-jupiter-engine:5.10.1"
truth = { module = "com.google.truth:truth" }
mockito = "org.mockito:mockito-core:5.0.0"
broken = { module = "x:y", version.ref = "nope" }

[bundles]
junit = ["junit-api", "junit-engine"]

[plugins]
kotlin-jvm = { id = "org.jetbrains.kotlin.jvm", version = "2.0.0" }
"#;

const G_ROOT: &str = r#"
buildscript {
  ext.kotlin_version = '1.9.22'
  dependencies {
    classpath "org.jetbrains.kotlin:kotlin-gradle-plugin:$kotlin_version"
  }
}
ext.versions = [okio: '3.9.0', retrofit: '2.11.0']
allprojects {
  group = GROUP
}
"#;

const G_LIB: &str = r#"
apply plugin: 'java-library'

def guavaVersion = '33.0-jre'

dependencies {
  api platform(libs.okhttp.bom)
  api libs.okhttp
  implementation "com.google.guava:guava:$guavaVersion"
  implementation "com.squareup.okio:okio:${versions.okio}"
  implementation group: 'org.slf4j', name: 'slf4j-api', version: '2.0.9'
  compileOnly 'org.projectlombok:lombok:1.18.30'
  annotationProcessor 'org.projectlombok:lombok:1.18.30'
  runtimeOnly 'com.h2database:h2:2.+'
  implementation deps.computed
  implementation "com.x:y:${System.getenv('V')}"
  implementation files('libs/local.jar')
  testImplementation libs.bundles.junit
  testImplementation(libs.truth) {
    exclude group: 'junit'
  }
  testImplementation libs.not.there
  testImplementation library("mockito")
  testImplementation library("unknown-alias")
  implementation libs.broken
  if (true) {
    implementation 'com.cond:cond:1.0'
  }
}
"#;

const G_APP: &str = r#"
plugins {
  id 'application'
  id 'com.github.johnrengelman.shadow' version '8.1.1'
  alias(libs.plugins.kotlin.jvm)
}
dependencies {
  implementation project(':lib')
  implementation project(path: ':tests:it')
  implementation 'com.google.guava:guava:33.0-jre'
  testImplementation 'com.google.guava:guava:33.0-jre'
  implementation project(':ghost')
  implementation project(":$computedName")
}
"#;

const G_IT: &str = "dependencies { testImplementation project(':app') }\n";

const G_LOGIC: &str =
    "plugins { id 'groovy-gradle-plugin' }\ndependencies { implementation 'com.logic:plugin:1' }\n";

const G_LIB_PROPS: &str = "POM_ARTIFACT_ID=demo-lib\n";

const G_LOCK: &str = "# lock\ncom.squareup.okhttp3:okhttp:4.12.0=compileClasspath,runtimeClasspath\norg.junit.jupiter:junit-jupiter-api:5.10.1=testCompileClasspath\nempty=annotationProcessor\nbad line\n";

fn groovy_repo() -> Vec<(&'static str, &'static str)> {
    vec![
        ("settings.gradle", G_SETTINGS),
        ("gradle.properties", G_PROPS),
        ("gradle/libs.versions.toml", G_CATALOG),
        ("build.gradle", G_ROOT),
        ("lib/build.gradle", G_LIB),
        ("lib/gradle.properties", G_LIB_PROPS),
        ("lib/gradle.lockfile", G_LOCK),
        ("app/build.gradle", G_APP),
        ("tests/it/build.gradle", G_IT),
        ("build-logic/build.gradle", G_LOGIC),
    ]
}

#[test]
fn gradle_groovy_modules_and_publications() {
    let out = run(&groovy_repo());
    let names: Vec<_> = out
        .modules
        .iter()
        .map(|m| (m.manifest_path.as_str(), m.name.as_deref(), m.role))
        .collect();
    assert_eq!(
        names,
        [
            ("build.gradle", Some("demo-root"), ModuleRole::Primary),
            ("lib/build.gradle", Some("lib"), ModuleRole::Primary),
            ("app/build.gradle", Some("app"), ModuleRole::Primary),
            // `tests/` is a fixture directory (parser::classify_role).
            ("tests/it/build.gradle", Some("it"), ModuleRole::Fixture),
            (
                "build-logic/build.gradle",
                Some("build-logic"),
                ModuleRole::BuildLogic
            ),
        ]
    );
    let root = module(&out, "build.gradle");
    assert_eq!(out.modules[1].parent, Some(root));
    assert!(
        out.modules
            .iter()
            .all(|m| m.build_system == BuildSystem::Gradle)
    );
    // Root aggregator and build logic do not publish; POM_ARTIFACT_ID wins.
    // app applies `application` and no publishing plugin.
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "project :app is an application"
    ));
    assert_eq!(
        pubs(&out),
        [(
            "com.demo:demo-lib".into(),
            Some("1.4.0".into()),
            Confidence::Inferred
        ),]
    );
}

#[test]
fn gradle_groovy_dependency_forms() {
    let out = run(&groovy_repo());
    let lib = "lib/build.gradle";

    let bom = one(&out, lib, "com.squareup.okhttp3:okhttp-bom");
    assert_eq!(
        (bom.scope, bom.source, raw(bom)),
        (Scope::Import, DepSource::VersionCatalog, Some("4.12.0"))
    );
    assert_eq!(bom.raw_name, "libs.okhttp.bom");
    let okhttp: Vec<_> = deps(&out, lib, "com.squareup.okhttp3:okhttp");
    let declared = okhttp
        .iter()
        .find(|d| d.source == DepSource::VersionCatalog)
        .unwrap();
    assert_eq!(
        (declared.scope, raw(declared)),
        (Scope::Compile, Some("4.12.0"))
    );
    let locked = okhttp
        .iter()
        .find(|d| d.source == DepSource::Locked)
        .unwrap();
    assert_eq!(locked.locked_version.as_deref(), Some("4.12.0"));
    assert_eq!(locked.provenance.path, "lib/gradle.lockfile");
    assert_eq!(locked.provenance.line, Some(2));
    let api = deps(&out, lib, "org.junit.jupiter:junit-jupiter-api");
    let locked_test = api.iter().find(|d| d.source == DepSource::Locked).unwrap();
    assert_eq!(locked_test.scope, Scope::Test);
    assert!(has_diag(&out, DiagCode::ParseError, "bad line"));

    // Local `def`, Groovy ext map, map notation.
    assert_eq!(
        raw(one(&out, lib, "com.google.guava:guava")),
        Some("33.0-jre")
    );
    assert_eq!(raw(one(&out, lib, "com.squareup.okio:okio")), Some("3.9.0"));
    let slf4j = one(&out, lib, "org.slf4j:slf4j-api");
    assert_eq!((slf4j.scope, raw(slf4j)), (Scope::Compile, Some("2.0.9")));

    // One row per fact: compileOnly and annotationProcessor each keep theirs.
    let mut lombok: Vec<Scope> = deps(&out, lib, "org.projectlombok:lombok")
        .iter()
        .map(|d| d.scope)
        .collect();
    lombok.sort();
    assert_eq!(lombok, [Scope::Build, Scope::Provided]);

    // Dynamic version: edge kept, version flagged.
    let h2 = one(&out, lib, "com.h2database:h2");
    assert_eq!(h2.scope, Scope::Runtime);
    assert_eq!(
        h2.constraint,
        Some(Constraint {
            raw: "2.+".into(),
            parsed: false
        })
    );
    assert_eq!(h2.target, Resolution::Pending);
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "dynamic version \"2.+\""
    ));

    // Version computed by code: edge kept, version unparsed.
    let xy = one(&out, lib, "com.x:y");
    assert!(!xy.constraint.as_ref().unwrap().parsed);
    assert_eq!(xy.target, Resolution::Pending);

    // Coordinate computed by code: unresolved, with the reason.
    let computed: Vec<_> = out
        .dependencies
        .iter()
        .filter(|d| d.raw_name == "deps.computed")
        .collect();
    assert_eq!(computed.len(), 1);
    assert!(
        matches!(&computed[0].target, Resolution::Unresolved { reason } if reason.starts_with("computed Gradle notation"))
    );
    assert!(
        !out.dependencies
            .iter()
            .any(|d| d.raw_name.contains("files"))
    );

    // Bundles and catalog aliases without versions.
    assert_eq!(
        raw(deps(&out, lib, "org.junit.jupiter:junit-jupiter-api")
            .into_iter()
            .find(|d| d.source == DepSource::VersionCatalog)
            .unwrap()),
        Some("strictly=[5.9,6.0[;prefer=5.10.1")
    );
    let engine = one(&out, lib, "org.junit.jupiter:junit-jupiter-engine");
    assert_eq!((engine.scope, raw(engine)), (Scope::Test, Some("5.10.1")));
    let truth = one(&out, lib, "com.google.truth:truth");
    assert_eq!((truth.scope, truth.constraint.clone()), (Scope::Test, None));
    assert!(has_diag(
        &out,
        DiagCode::UnknownCatalogAlias,
        "libs.not.there"
    ));
    assert!(out.dependencies.iter().any(|d| d.raw_name == "libs.not.there"
        && matches!(&d.target, Resolution::Unresolved { reason } if reason.contains("unknown catalog alias"))));
    let broken = one(&out, lib, "x:y");
    assert_eq!(
        broken.constraint,
        Some(Constraint {
            raw: "version.ref=nope".into(),
            parsed: false
        })
    );
    // Repo-defined catalog helper with a literal alias: a noted guess.
    let mockito = one(&out, lib, "org.mockito:mockito-core");
    assert_eq!(
        (mockito.source, raw(mockito)),
        (DepSource::VersionCatalog, Some("5.0.0"))
    );
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "through helper library"
    ));
    assert!(
        out.dependencies
            .iter()
            .any(|d| d.raw_name == "library(\"unknown-alias\")"
                && matches!(d.target, Resolution::Unresolved { .. }))
    );
    // Inside a control-flow block.
    assert_eq!(raw(one(&out, lib, "com.cond:cond")), Some("1.0"));

    // Root: buildscript classpath with an ext variable.
    let kgp = one(
        &out,
        "build.gradle",
        "org.jetbrains.kotlin:kotlin-gradle-plugin",
    );
    assert_eq!((kgp.scope, raw(kgp)), (Scope::Build, Some("1.9.22")));
}

#[test]
fn gradle_groovy_projects_plugins_and_dedupe() {
    let out = run(&groovy_repo());
    let app = "app/build.gradle";
    let lib = module(&out, "lib/build.gradle");
    let it = module(&out, "tests/it/build.gradle");

    let to_lib = one(&out, app, "com.demo:demo-lib");
    assert_eq!(to_lib.target, Resolution::InternalResolved { module: lib });
    assert_eq!(to_lib.raw_name, "project(\":lib\")");
    assert_eq!(
        one(&out, app, "com.demo:it").target,
        Resolution::InternalResolved { module: it }
    );
    let ghost: Vec<_> = out
        .dependencies
        .iter()
        .filter(|d| d.raw_name.contains(":ghost"))
        .collect();
    assert!(
        matches!(&ghost[0].target, Resolution::Unresolved { reason } if reason.contains("matches no project"))
    );
    assert!(out.dependencies.iter().any(|d| d.raw_name == "project(\":$computedName\")"
        && matches!(&d.target, Resolution::Unresolved { reason } if reason.starts_with("project path needs evaluation"))));
    // Test edge back to app from the it project.
    assert_eq!(
        one(&out, "tests/it/build.gradle", "com.demo:app").scope,
        Scope::Test
    );

    // implementation + testImplementation of one coordinate: a row each.
    let mut guava: Vec<Scope> = deps(&out, app, "com.google.guava:guava")
        .iter()
        .map(|d| d.scope)
        .collect();
    guava.sort();
    assert_eq!(guava, [Scope::Compile, Scope::Test]);

    // Plugins: core skipped, literal id + version, catalog alias.
    let shadow = one(
        &out,
        app,
        "com.github.johnrengelman.shadow:com.github.johnrengelman.shadow.gradle.plugin",
    );
    assert_eq!((shadow.scope, raw(shadow)), (Scope::Build, Some("8.1.1")));
    let kjvm = one(
        &out,
        app,
        "org.jetbrains.kotlin.jvm:org.jetbrains.kotlin.jvm.gradle.plugin",
    );
    assert_eq!(
        (kjvm.source, raw(kjvm)),
        (DepSource::VersionCatalog, Some("2.0.0"))
    );
    assert!(
        !out.dependencies
            .iter()
            .any(|d| d.coordinate.name.contains("application"))
    );
}

#[test]
fn gradle_groovy_fixtures_never_panic() {
    assert_robust(&groovy_repo());
}

// ------------------------------------------------------------------ Gradle (Kotlin DSL)

const K_SETTINGS: &str = r#"
pluginManagement {
  includeBuild("build-logic")
  plugins { id("ignored.in.pm") version "1" }
}
rootProject.name = "kroot"
include(":core", ":mockserver", ":ext:extra-utils")
project(":mockserver").name = "mockserver3"
include(":bom")
project(":bom").projectDir = file("platform/bom")
fun module(path: String) {
  include(path)
}
module("helpers")
module("other")
listOf("a", "b").forEach { include(it) }
"#;

const K_ROOT: &str = r#"
plugins {
  kotlin("jvm") version "2.0.0" apply false
}
"#;

const K_CORE: &str = r#"
plugins {
  id("kroot.publish-conventions")
  id("org.jetbrains.kotlin.multiplatform")
}
version = "3.0.0"
val coroutinesVersion: String by project
kotlin {
  sourceSets {
    commonMain.dependencies {
      api("org.jetbrains.kotlinx:kotlinx-coroutines-core:$coroutinesVersion")
      implementation(kotlin("stdlib"))
      implementation(projects.mockserver3)
      implementation(projects.ext.extraUtils)
    }
    val jvmTest by getting {
      dependencies {
        implementation(kotlin("test-junit", "2.0.0"))
        implementation(libs.findLibrary("x").get())
      }
    }
    named("jsTest") {
      dependencies { implementation("org.test:jsonly:1") }
    }
  }
}
dependencies {
  "implementation"("com.quoted:q:1")
  add("api", "com.added:a:2")
  compileOnly(project.dependencies.platform("io.netty:netty-bom:4.1.100.Final"))
  implementation(enforcedPlatform(project(":bom")))
  implementation(group = "com.kmap", name = "kmap", version = "0.1")
  implementation("com.version:${libs.versions.v.get()}")
  constraints {
    implementation("com.constraint:c:9")
  }
}
"#;

const K_CONVENTION: &str = r#"
plugins { id("kroot.base-conventions"); `maven-publish` }
group = providers.gradleProperty("publishGroup").getOrElse(artifactGroup)
"#;

const K_BASE_CONVENTION: &str = r#"
group = "io.kroot"
val check = tasks.register<Verify>("verifyAll") {
  group = "verification"
}
dependencies {
  testImplementation("org.conv:dep:1")
}
"#;

const K_MOCK: &str = r#"
dependencies {
  api(project(":core"))
}
mavenPublishing {
  coordinates("io.kroot.mock", "mock-server", "3.0.0")
}
"#;

const K_EXTRA: &str = r#"
base { archivesName.set("kroot-extra") }
dependencies { testImplementation("org.junit.jupiter:junit-jupiter:5.10.1") }
"#;

const K_BOM: &str = "plugins { `java-platform`; id(\"kroot.publish-conventions\") }\n";

const K_PROPS: &str = "coroutinesVersion=1.8.0\n";

const K_CATALOG: &str = "[versions]\nv = \"7\"\n";

fn kotlin_repo() -> Vec<(&'static str, &'static str)> {
    vec![
        ("settings.gradle.kts", K_SETTINGS),
        ("gradle.properties", K_PROPS),
        ("gradle/libs.versions.toml", K_CATALOG),
        ("build.gradle.kts", K_ROOT),
        ("core/build.gradle.kts", K_CORE),
        ("mockserver/build.gradle.kts", K_MOCK),
        ("ext/extra-utils/build.gradle.kts", K_EXTRA),
        ("platform/bom/bom.gradle.kts", K_BOM),
        (
            "build-logic/src/main/kotlin/kroot.publish-conventions.gradle.kts",
            K_CONVENTION,
        ),
        (
            "build-logic/src/main/kotlin/kroot.base-conventions.gradle.kts",
            K_BASE_CONVENTION,
        ),
        (
            "build-logic/settings.gradle.kts",
            "rootProject.name = \"build-logic\"\n",
        ),
        ("build-logic/build.gradle.kts", "plugins { `kotlin-dsl` }\n"),
    ]
}

#[test]
fn gradle_kotlin_settings_conventions_and_publications() {
    let out = run(&kotlin_repo());
    let logic = module(&out, "build-logic/build.gradle.kts");
    assert_eq!(out.modules[logic.0 as usize].role, ModuleRole::BuildLogic);
    let mock = &out.modules[module(&out, "mockserver/build.gradle.kts").0 as usize];
    assert_eq!(mock.name.as_deref(), Some("mockserver3"));
    assert_eq!(
        pubs(&out),
        [
            // vanniktech coordinates(), all literal.
            (
                "io.kroot.mock:mock-server".into(),
                Some("3.0.0".into()),
                Confidence::Exact
            ),
            // `<dir>/<dir>.gradle.kts` + projectDir + convention-plugin group.
            ("io.kroot:bom".into(), None, Confidence::Inferred),
            (
                "io.kroot:core".into(),
                Some("3.0.0".into()),
                Confidence::Inferred
            ),
        ],
        "extra-utils has no static group; root and build-logic do not publish"
    );
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "helper module(...)"
    ));
    // A computed group in a convention was bypassed: flagged on the publication.
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "through a fallback group"
    ));
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "include(it)"
    ));
    // extra-utils applies no publishing plugin while other projects do.
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "project :ext:extra-utils applies no publishing plugin"
    ));
}

#[test]
fn gradle_kotlin_dependency_forms() {
    let out = run(&kotlin_repo());
    let core = "core/build.gradle.kts";

    let co = one(&out, core, "org.jetbrains.kotlinx:kotlinx-coroutines-core");
    assert_eq!((co.scope, raw(co)), (Scope::Compile, Some("1.8.0")));
    assert_eq!(
        (one(&out, core, "org.jetbrains.kotlin:kotlin-stdlib").scope),
        Scope::Compile
    );
    let kt = one(&out, core, "org.jetbrains.kotlin:kotlin-test-junit");
    assert_eq!((kt.scope, raw(kt)), (Scope::Test, Some("2.0.0")));
    assert_eq!(one(&out, core, "org.test:jsonly").scope, Scope::Test);

    // Typesafe accessors match renamed and nested projects.
    let mock = module(&out, "mockserver/build.gradle.kts");
    let extra = module(&out, "ext/extra-utils/build.gradle.kts");
    assert_eq!(
        one(&out, core, "io.kroot.mock:mock-server").target,
        Resolution::InternalResolved { module: mock }
    );
    let to_extra: Vec<_> = out
        .dependencies
        .iter()
        .filter(|d| d.raw_name == "projects.ext.extraUtils")
        .collect();
    assert_eq!(
        to_extra[0].target,
        Resolution::InternalResolved { module: extra }
    );

    // Quoted configuration, add(), qualified platform, enforcedPlatform(project).
    assert_eq!(raw(one(&out, core, "com.quoted:q")), Some("1"));
    assert_eq!(raw(one(&out, core, "com.added:a")), Some("2"));
    let netty = one(&out, core, "io.netty:netty-bom");
    assert_eq!(netty.scope, Scope::Import);
    let bom = one(&out, core, "io.kroot:bom");
    assert_eq!(
        (bom.scope, &bom.target),
        (
            Scope::Import,
            &Resolution::InternalResolved {
                module: module(&out, "platform/bom/bom.gradle.kts")
            }
        )
    );
    // Kotlin named-argument map notation.
    assert_eq!(raw(one(&out, core, "com.kmap:kmap")), Some("0.1"));
    // Catalog version accessor inside a template... in the artifact slot.
    assert!(deps(&out, core, "com.version:7").len() == 1);
    // Constraints are not dependencies.
    assert!(deps(&out, core, "com.constraint:c").is_empty());
    // findLibrary(...) is code: unresolved.
    assert!(
        out.dependencies
            .iter()
            .any(|d| d.raw_name.starts_with("libs.findLibrary")
                && matches!(d.target, Resolution::Unresolved { .. }))
    );

    // Dependencies of applied convention plugins, cited in the plugin.
    let conv = one(&out, core, "org.conv:dep");
    assert_eq!(conv.scope, Scope::Test);
    assert_eq!(
        conv.provenance.path,
        "build-logic/src/main/kotlin/kroot.base-conventions.gradle.kts"
    );
    assert!(deps(&out, "mockserver/build.gradle.kts", "org.conv:dep").is_empty());

    // Edge back from mockserver to core is internal.
    assert_eq!(
        one(&out, "mockserver/build.gradle.kts", "io.kroot:core").target,
        Resolution::InternalResolved {
            module: module(&out, core)
        }
    );
    // Plugins from the root (apply false) and from pluginManagement.
    let kjvm = one(
        &out,
        "build.gradle.kts",
        "org.jetbrains.kotlin.jvm:org.jetbrains.kotlin.jvm.gradle.plugin",
    );
    assert_eq!(raw(kjvm), Some("2.0.0"));
    assert!(
        !out.dependencies
            .iter()
            .any(|d| d.coordinate.name.contains("ignored.in.pm"))
    );
    // In-repo convention plugins are not external plugin edges.
    assert!(
        !out.dependencies
            .iter()
            .any(|d| d.coordinate.name.contains("conventions"))
    );
}

#[test]
fn gradle_kotlin_fixtures_never_panic() {
    assert_robust(&kotlin_repo());
}

#[test]
fn caps_limit_facts_per_file() {
    let body: String = (0..50)
        .map(|i| format!("  implementation(\"g:a{i}:1\")\n"))
        .collect();
    let script = format!("dependencies {{\n{body}}}\n");
    let fs = files(&[("build.gradle.kts", script.as_str())]);
    let s = snap("x");
    let limits = Limits {
        max_facts_per_file: 10,
        ..Limits::DEFAULT
    };
    let out = JvmParser.parse(&ParseInput {
        snapshot: &s,
        files: &fs,
        unread: &[],
        gitlinks: &[],
        symlinks: &[],
        superproject_url: "",
        limits: &limits,
    });
    assert_eq!(out.modules.len() + out.dependencies.len(), 10);
    assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::CountCap));
}

/// Run over T0's default branches and write counts to
/// `<data-dir>/depgraph/jvm-t0.json`. Two passes: a
/// [`PomIndex`] over every repo, then [`JvmCorpusParser`].
#[test]
#[ignore = "reads the T0 mirrors; run with --ignored"]
fn t0_report() {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    let manifest_path = std::env::var("T0_MANIFEST").unwrap_or_else(|_| {
        lanternfish_core::DataLayout::from_env()
            .manifest("T0")
            .to_string_lossy()
            .into_owned()
    });
    let manifest = lanternfish_core::Manifest::load(std::path::Path::new(&manifest_path)).unwrap();

    /// Pass 1: collects the JVM files of each snapshot.
    #[derive(Debug, Default)]
    struct Collect(Mutex<Vec<(SnapshotId, Vec<SourceFile>)>>);
    impl EcosystemParser for Collect {
        fn group(&self) -> ParserGroup {
            ParserGroup::Jvm
        }
        fn ecosystems(&self) -> &'static [Ecosystem] {
            &[Ecosystem::Maven]
        }
        fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
            detect_jvm(paths)
        }
        fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
            if let Ok(mut v) = self.0.lock() {
                v.push((input.snapshot.clone(), input.files.to_vec()));
            }
            ParseOutput::default()
        }
    }
    let collect = Collect::default();
    let limits = Limits::DEFAULT;
    for repo in &manifest.repos {
        let Some(rf) = crate::default_ref(repo) else {
            continue;
        };
        crate::extract_snapshot(repo, rf, &[&collect], &limits).unwrap();
    }
    let snaps = collect.0.into_inner().unwrap();
    let mut index = PomIndex::new();
    for (s, fs) in &snaps {
        index.add_snapshot(s, fs, &limits);
    }
    let parser = JvmCorpusParser::new(Arc::new(index));

    let mut report = serde_json::Map::new();
    let mut tot: BTreeMap<String, usize> = BTreeMap::new();
    let mut diag_codes: BTreeMap<String, usize> = BTreeMap::new();
    let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
    let mut targets: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_repo = serde_json::Map::new();
    let mut all_pubs: Vec<(String, String, String)> = Vec::new();
    let mut all_deps: Vec<serde_json::Value> = Vec::new();
    for (s, fs) in &snaps {
        if fs.is_empty() {
            continue;
        }
        let out = parser.parse(&ParseInput {
            snapshot: s,
            files: fs,
            unread: &[],
            gitlinks: &[],
            symlinks: &[],
            superproject_url: "",
            limits: &limits,
        });
        *tot.entry("files".into()).or_default() += fs.len();
        *tot.entry("modules".into()).or_default() += out.modules.len();
        *tot.entry("publications".into()).or_default() += out.publications.len();
        *tot.entry("dependencies".into()).or_default() += out.dependencies.len();
        *tot.entry("diagnostics".into()).or_default() += out.diagnostics.len();
        for m in &out.modules {
            *tot.entry(format!("modules.{:?}", m.build_system))
                .or_default() += 1;
        }
        for d in &out.diagnostics {
            *diag_codes.entry(format!("{:?}", d.code)).or_default() += 1;
            if d.message
                .starts_with("parent chain continues in corpus repo")
            {
                *tot.entry("maven_parents_in_corpus".into()).or_default() += 1;
            }
            if d.code == DiagCode::ExternalParent && d.message.contains("is not in the corpus") {
                *tot.entry("maven_parents_outside_corpus".into())
                    .or_default() += 1;
            }
        }
        for d in &out.dependencies {
            let k = match &d.target {
                Resolution::Unresolved { reason } => {
                    let short =
                        if let Some(rest) = reason.strip_prefix("computed Gradle notation: ") {
                            let head: String = rest
                                .split(['(', '.', ' '])
                                .next()
                                .unwrap_or(rest)
                                .chars()
                                .take(40)
                                .collect();
                            format!("computed Gradle notation: {head}(...)")
                        } else if reason.contains("matches no project") {
                            "project reference matches no project in the build".to_string()
                        } else if reason.starts_with("project path needs evaluation") {
                            "project path needs evaluation".to_string()
                        } else if reason.starts_with("not group:artifact") {
                            "not group:artifact notation".to_string()
                        } else if reason.starts_with("property ") {
                            "Maven property undefined".to_string()
                        } else {
                            reason.chars().take(60).collect()
                        };
                    *reasons.entry(short).or_default() += 1;
                    "unresolved"
                }
                Resolution::InternalResolved { .. } => "internal-resolved",
                Resolution::Pending => "pending",
                _ => "other",
            };
            *targets.entry(k.into()).or_default() += 1;
            if d.constraint.as_ref().is_some_and(|c| !c.parsed) {
                *targets.entry("version-unparsed".into()).or_default() += 1;
            }
            let m = &out.modules[d.module.0 as usize];
            all_deps.push(serde_json::json!({
                "repo": s.repo_id, "module": m.manifest_path, "role": m.role,
                "coord": d.coordinate.name, "scope": d.scope, "source": d.source,
                "version": d.constraint.as_ref().map(|c| c.raw.clone()),
                "locked": d.locked_version, "target": d.target,
                "cite": d.provenance.cite(s),
            }));
        }
        for p in &out.publications {
            all_pubs.push((
                p.coordinate.name.clone(),
                s.repo_id.clone(),
                out.modules[p.module.0 as usize].manifest_path.clone(),
            ));
        }
        per_repo.insert(
            s.repo_id.clone(),
            serde_json::json!({
                "files": fs.len(),
                "modules": out.modules.len(),
                "publications": out.publications.len(),
                "dependencies": out.dependencies.len(),
                "diagnostics": out.diagnostics.len(),
            }),
        );
    }
    // Cross-repo edges by publication coordinate (spot check only).
    let mut pub_repos: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (c, r, _) in &all_pubs {
        pub_repos.entry(c.as_str()).or_default().push(r.as_str());
    }
    let mut cross: BTreeMap<String, usize> = BTreeMap::new();
    for d in &all_deps {
        let (Some(c), Some(r)) = (d["coord"].as_str(), d["repo"].as_str()) else {
            continue;
        };
        if let Some(rs) = pub_repos.get(c) {
            if rs.iter().any(|x| *x != r) && d["role"] == "primary" {
                let mut owners: Vec<&str> = rs.clone();
                owners.dedup();
                *cross
                    .entry(format!("{r} -> {} ({c})", owners.join("|")))
                    .or_default() += 1;
            }
        }
    }
    report.insert("totals".into(), serde_json::to_value(&tot).unwrap());
    report.insert(
        "diagnostics_by_code".into(),
        serde_json::to_value(&diag_codes).unwrap(),
    );
    report.insert(
        "dependency_targets".into(),
        serde_json::to_value(&targets).unwrap(),
    );
    report.insert(
        "unresolved_reasons".into(),
        serde_json::to_value(&reasons).unwrap(),
    );
    report.insert("per_repo".into(), serde_json::Value::Object(per_repo));
    report.insert(
        "cross_repo_edges".into(),
        serde_json::to_value(&cross).unwrap(),
    );
    report.insert(
        "publications".into(),
        serde_json::to_value(&all_pubs).unwrap(),
    );
    let dir = lanternfish_core::DataLayout::from_env()
        .root()
        .join("depgraph");
    let dir = dir.as_path();
    std::fs::write(
        dir.join("jvm-t0.json"),
        serde_json::to_string_pretty(&serde_json::Value::Object(report)).unwrap(),
    )
    .unwrap();
    std::fs::write(
        dir.join("jvm-t0-deps.json"),
        serde_json::to_string(&all_deps).unwrap(),
    )
    .unwrap();
    println!("{tot:?}\n{diag_codes:?}\n{targets:?}");
}

// ------------------------------------------------------------------ adversarial fan-out

fn timed(spec: &[(&str, &str)]) -> (ParseOutput, std::time::Duration) {
    let t = std::time::Instant::now();
    let out = run(spec);
    (out, t.elapsed())
}

#[test]
fn gradle_template_fan_out_is_bounded() {
    // v0 -> 10 x v1 -> 10 x v2 ... 16 levels: 10^16 expansions unbounded.
    let mut script = String::from("val v16 = \"0123456789\"\n");
    for i in (0..16).rev() {
        script.push_str(&format!(
            "val v{i} = \"{}\"\n",
            format!("$v{}", i + 1).repeat(10)
        ));
    }
    script.push_str(
        "dependencies {\n  implementation(\"g:a:$v0\")\n  implementation(\"g:$v0:1\")\n}\n",
    );
    let (out, took) = timed(&[("build.gradle.kts", script.as_str())]);
    assert!(took.as_secs() < 5, "took {took:?}");
    assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
    let ver = deps(&out, "build.gradle.kts", "g:a");
    assert!(!ver[0].constraint.as_ref().unwrap().parsed);
    assert!(
        out.dependencies
            .iter()
            .any(|d| matches!(d.target, Resolution::Unresolved { .. }))
    );
}

#[test]
fn maven_bom_import_fan_out_is_bounded() {
    let import = "<dependency><groupId>g</groupId><artifactId>{A}</artifactId><version>1</version><type>pom</type><scope>import</scope></dependency>";
    let many = |target: &str| import.replace("{A}", target).repeat(1000);
    let a = format!(
        "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version><dependencyManagement><dependencies>{}{}</dependencies></dependencyManagement><dependencies><dependency><groupId>x</groupId><artifactId>y</artifactId></dependency></dependencies></project>",
        many("a"),
        many("b")
    );
    let b = format!(
        "<project><groupId>g</groupId><artifactId>b</artifactId><version>1</version><dependencyManagement><dependencies>{}</dependencies></dependencyManagement></project>",
        many("a")
    );
    let (out, took) = timed(&[("a/pom.xml", a.as_str()), ("b/pom.xml", b.as_str())]);
    assert!(took.as_secs() < 5, "took {took:?}");
    assert_eq!(out.modules.len(), 2);
}

#[test]
fn maven_interpolation_length_is_bounded() {
    let y = "z".repeat(60_000);
    let x = "${y}".repeat(2_000);
    let pom = format!(
        "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version><properties><y>{y}</y><x>{x}</x></properties><dependencies><dependency><groupId>p</groupId><artifactId>q</artifactId><version>${{x}}</version></dependency></dependencies></project>"
    );
    let (out, took) = timed(&[("pom.xml", pom.as_str())]);
    assert!(took.as_secs() < 5, "took {took:?}");
    assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
    let d = one(&out, "pom.xml", "p:q");
    assert!(!d.constraint.as_ref().unwrap().parsed);
}

#[test]
fn toml_wide_inline_tables_are_bounded() {
    let body: String = (0..5000).map(|i| format!("k{i}.x = 1, ")).collect();
    let cat = format!("[libraries]\na = {{ {body}module = \"g:a\" }}\n");
    let (out, took) = timed(&[("gradle/libs.versions.toml", cat.as_str())]);
    assert!(took.as_secs() < 5, "took {took:?}");
    assert!(out.diagnostics.iter().any(|d| d.code == DiagCode::DepthCap));
}

/// JUnit derives each module's group from its name in build-logic Kotlin
/// (`ProjectExtensions.kt`); the publishing convention sets
/// `group = buildParameters.publishing.group.getOrElse(artifactGroup)`.
fn junit_like_repo() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "settings.gradle.kts",
            "rootProject.name = \"junit-framework\"\ninclude(\"junit-jupiter-api\")\ninclude(\"junit-platform-launcher\")\ninclude(\"junit-vintage-engine\")\ninclude(\"junit-bom\")\ninclude(\"jupiter-tests\")\n",
        ),
        ("build.gradle.kts", "group = \"org.junit\"\n"),
        (
            "gradle/base/dsl-extensions/src/main/kotlin/junitbuild/extensions/ProjectExtensions.kt",
            r#"package junitbuild.extensions
val Project.javaModuleName: String
    get() = toModuleName(name)
private fun toModuleName(name: String) = "org.${name.replace('-', '.')}"
val Project.artifactGroup: String
    get() = toArtifactGroup(name)
private fun toArtifactGroup(name: String) = when {
    name.startsWith("junit-jupiter") -> "org.junit.jupiter"
    name.startsWith("junit-platform") -> "org.junit.platform"
    name.startsWith("junit-vintage") -> "org.junit.vintage"
    else -> "org.junit"
}
"#,
        ),
        (
            "gradle/plugins/common/src/main/kotlin/junitbuild.publishing-conventions.gradle.kts",
            "plugins {\n\t`maven-publish`\n}\ngroup = buildParameters.publishing.group.getOrElse(artifactGroup)\n",
        ),
        (
            "junit-jupiter-api/build.gradle.kts",
            "plugins { id(\"junitbuild.publishing-conventions\") }\n",
        ),
        (
            "junit-platform-launcher/build.gradle.kts",
            "plugins { id(\"junitbuild.publishing-conventions\") }\n",
        ),
        (
            "junit-vintage-engine/build.gradle.kts",
            "plugins { id(\"junitbuild.publishing-conventions\") }\ndependencies {\n  implementation(\"org.junit.platform:junit-platform-launcher:1.0\")\n}\n",
        ),
        (
            "junit-bom/build.gradle.kts",
            "plugins { id(\"junitbuild.publishing-conventions\") }\n",
        ),
        (
            "jupiter-tests/build.gradle.kts",
            "plugins { id(\"junitbuild.publishing-conventions\") }\ndependencies { testImplementation(projects.junitJupiterApi) }\n",
        ),
    ]
}

#[test]
fn gradle_group_from_build_logic_name_rule() {
    let out = run(&junit_like_repo());
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    for want in [
        "org.junit.jupiter:junit-jupiter-api",
        "org.junit.platform:junit-platform-launcher",
        "org.junit.vintage:junit-vintage-engine",
        "org.junit:junit-bom",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} missing: {names:?}");
    }
    assert!(!names.iter().any(|n| n == "org.junit:junit-jupiter-api"));
    // The rule replaced the fallback: no "may be wrong" warning remains.
    assert!(!has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "through a fallback group"
    ));
    // In-repo coordinate dependencies resolve against the rule's group.
    let d = deps(
        &out,
        "junit-vintage-engine/build.gradle.kts",
        "org.junit.platform:junit-platform-launcher",
    );
    assert_eq!(d.len(), 1);
    assert!(matches!(d[0].target, Resolution::InternalResolved { .. }));
}

#[test]
fn name_rule_rejects_non_literal_tables() {
    let rules = gradle::scan_name_rules(
        "val Project.g: String get() = f(name)\nfun f(name: String) = when {\n  name.startsWith(\"a\") -> \"x.a\"\n  name.length > 3 -> \"x.long\"\n  else -> \"x\"\n}\nval Project.h get() = when { name == \"b\" || name.endsWith(\"-c\") -> \"y\" }\n",
        64,
    );
    assert!(
        !rules.contains_key("g"),
        "a computed condition rejects the table"
    );
    let h = rules.get("h").expect("literal table kept");
    assert_eq!(h.apply("b"), Some("y".to_string()));
    assert_eq!(h.apply("z-c"), Some("y".to_string()));
    assert_eq!(h.apply("z"), None);
    assert!(gradle::is_build_logic_kotlin(
        "gradle/base/x/src/main/kotlin/a/B.kt"
    ));
    assert!(gradle::is_build_logic_kotlin(
        "build-logic/src/main/kotlin/B.kt"
    ));
    assert!(!gradle::is_build_logic_kotlin("core/src/main/kotlin/B.kt"));
    assert!(!gradle::is_build_logic_kotlin(
        "gradle/src/test/kotlin/B.kt"
    ));
}

#[test]
fn utf8_bom_is_stripped_from_poms_and_catalogs() {
    let pom = "\u{FEFF}<project><groupId>com.bom</groupId><artifactId>b</artifactId><version>1</version>\
               <dependencies><dependency><groupId>g</groupId><artifactId>a</artifactId><version>2</version></dependency></dependencies></project>";
    let out = run(&[("bom8/pom.xml", pom)]);
    assert_eq!(pubs(&out)[0].0, "com.bom:b");
    assert_eq!(deps(&out, "bom8/pom.xml", "g:a").len(), 1);
    assert!(!has_diag(&out, DiagCode::ParseError, ""));

    let out = run(&[
        (
            "gradle/libs.versions.toml",
            "\u{FEFF}[libraries]\nok = \"com.cat:ok:1.0\"\n",
        ),
        ("settings.gradle.kts", "rootProject.name = \"h4\"\n"),
        (
            "build.gradle.kts",
            "group = \"h\"\ndependencies { implementation(libs.ok) }\n",
        ),
    ]);
    let d = deps(&out, "build.gradle.kts", "com.cat:ok");
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].target, Resolution::Pending);
    assert!(!has_diag(&out, DiagCode::ParseError, ""));
}

#[test]
fn every_dependency_fact_keeps_its_row_and_citation() {
    let out = run(&[
        (
            "gradle/libs.versions.toml",
            "[libraries]\nok = \"com.cat:ok:1.0\"\n",
        ),
        (
            "settings.gradle.kts",
            "rootProject.name = \"h3\"\ninclude(\"app\")\n",
        ),
        (
            "app/build.gradle.kts",
            "dependencies {\n  implementation(libs.ok)\n  testImplementation(libs.ok)\n  implementation(platform(libs.ok))\n\n  testImplementation(\"com.x:y:1\")\n  implementation(\"com.x:y:2\")\n}\n",
        ),
    ]);
    let app = "app/build.gradle.kts";
    let mut ok: Vec<(Option<u32>, Scope)> = deps(&out, app, "com.cat:ok")
        .iter()
        .map(|d| (d.provenance.line, d.scope))
        .collect();
    ok.sort();
    assert_eq!(
        ok,
        [
            (Some(2), Scope::Compile),
            (Some(3), Scope::Test),
            (Some(4), Scope::Import)
        ]
    );
    let mut y: Vec<(Option<u32>, Scope, Option<&str>)> = deps(&out, app, "com.x:y")
        .iter()
        .map(|d| (d.provenance.line, d.scope, raw(d)))
        .collect();
    y.sort();
    assert_eq!(
        y,
        [
            (Some(6), Scope::Test, Some("1")),
            (Some(7), Scope::Compile, Some("2"))
        ]
    );
}

#[test]
fn gradle_only_publishing_projects_publish() {
    // ktor-like: library projects reach a publishing plugin through
    // conventions, internal/test projects do not.
    let out = run(&[
        (
            "settings.gradle.kts",
            "rootProject.name = \"k\"\ninclude(\":core\", \":core-tests\", \":demo-app\", \":catalog-lib\")\n",
        ),
        (
            "gradle/libs.versions.toml",
            "[plugins]\nvan = { id = \"com.vanniktech.maven.publish\", version = \"0.30.0\" }\n",
        ),
        (
            "build.gradle.kts",
            "group = \"io.k\"\nsubprojects { group = \"io.k\" }\n",
        ),
        (
            "build-logic/src/main/kotlin/kb.kmp.gradle.kts",
            "plugins { id(\"org.jetbrains.kotlin.multiplatform\") }\n",
        ),
        (
            "build-logic/src/main/kotlin/kb.publish.gradle.kts",
            "plugins { `maven-publish` }\npublishing { }\n",
        ),
        (
            "build-logic/src/main/kotlin/kb.library.gradle.kts",
            "plugins { id(\"kb.kmp\"); id(\"kb.publish\") }\n",
        ),
        (
            "build-logic/src/main/kotlin/kb.internal.gradle.kts",
            "plugins { id(\"kb.kmp\") }\n",
        ),
        ("build-logic/build.gradle.kts", "plugins { `kotlin-dsl` }\n"),
        ("core/build.gradle.kts", "plugins { id(\"kb.library\") }\n"),
        (
            "core-tests/build.gradle.kts",
            "plugins { id(\"kb.internal\") }\ndependencies { implementation(project(\":core\")) }\n",
        ),
        (
            "demo-app/build.gradle.kts",
            "plugins { id(\"com.android.application\") }\n",
        ),
        (
            "catalog-lib/build.gradle.kts",
            "plugins { alias(libs.plugins.van) }\n",
        ),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["io.k:catalog-lib", "io.k:core"]);
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "project :core-tests applies no publishing plugin"
    ));
    // Internal project() links still resolve to the unpublished module.
    let d = deps(&out, "core-tests/build.gradle.kts", "io.k:core");
    assert!(matches!(d[0].target, Resolution::InternalResolved { .. }));

    // Root `subprojects { apply(plugin = "maven-publish") }` publishes all.
    let out = run(&[
        ("settings.gradle", "include 'a', 'b'\n"),
        (
            "build.gradle",
            "subprojects {\n  apply plugin: 'maven-publish'\n  group = 'io.s'\n}\n",
        ),
        ("a/build.gradle", "plugins { id 'java-library' }\n"),
        ("b/build.gradle", "plugins { id 'java-library' }\n"),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["io.s:a", "io.s:b"]);

    // kotlinx.coroutines: `configure(subprojects.filter { ... }) {
    // apply(plugin = "pub-conventions") }` from the root (filter unevaluated).
    let out = run(&[
        ("settings.gradle.kts", "include(\":c-core\", \":c-test\")\n"),
        (
            "build.gradle.kts",
            "allprojects { group = \"io.c\" }\nconfigure(subprojects.filter { it.name != \"x\" }) {\n    apply(plugin = \"pub-conventions\")\n}\n",
        ),
        (
            "buildSrc/src/main/kotlin/pub-conventions.gradle.kts",
            "plugins { `maven-publish` }\n",
        ),
        ("buildSrc/build.gradle.kts", "plugins { `kotlin-dsl` }\n"),
        (
            "c-core/build.gradle.kts",
            "plugins { id(\"pub-conventions\") }\n",
        ),
        ("c-test/build.gradle.kts", "plugins { kotlin(\"jvm\") }\n"),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["io.c:c-core", "io.c:c-test"]);

    // No visible publishing anywhere: libraries keep inferred coordinates,
    // a Spring Boot application does not publish.
    let out = run(&[
        ("settings.gradle", "include 'lib', 'web'\n"),
        ("build.gradle", "allprojects { group = 'io.n' }\n"),
        ("lib/build.gradle", "plugins { id 'java-library' }\n"),
        (
            "web/build.gradle",
            "plugins { id 'org.springframework.boot' version '3.3.0' }\n",
        ),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["io.n:lib"]);
}

#[test]
fn malformed_jvm_coordinates_are_not_coordinates() {
    let out = run(&[
        ("settings.gradle", "rootProject.name = 'g'\n"),
        (
            "build.gradle",
            "group = 'io.g'\ndependencies {\n  implementation \"a:b:c:d:e:f:g\"\n}\n",
        ),
    ]);
    let d: Vec<_> = out
        .dependencies
        .iter()
        .filter(|d| d.raw_name.contains("a:b:c:d"))
        .collect();
    assert_eq!(d.len(), 1);
    assert!(
        matches!(&d[0].target, Resolution::Unresolved { reason } if reason.contains("not group:artifact")),
        "{:?}",
        d[0].target
    );

    // XML entity references stay literal (no DTD processing) and never
    // make a publication version or coordinate.
    let pom = "<?xml version=\"1.0\"?>\n<!DOCTYPE project [<!ENTITY e11 \"1.0\"><!ENTITY g \"x\">]>\n<project><groupId>h.bomb</groupId><artifactId>bomb</artifactId><version>&e11;</version></project>\n";
    let out = run(&[("pom.xml", pom)]);
    assert_eq!(
        pubs(&out),
        [("h.bomb:bomb".to_string(), None, Confidence::Exact)]
    );
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "unexpanded reference"
    ));
    let pom =
        "<project><groupId>&g;</groupId><artifactId>x</artifactId><version>1</version></project>\n";
    assert!(run(&[("pom.xml", pom)]).publications.is_empty());
}

/// JUnit shape: the publishing convention is applied only under
/// `if (project.isMavenized)`, and the settings include helper passes
/// `mavenized = true` for the published projects only (default `false`).
fn conditional_publishing_repo() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "settings.gradle.kts",
            r#"rootProject.name = "jf"
run {
    fun includeProject(name: String, mavenized: Boolean = false, modular: Boolean = false) {
        include(name)
        project(rootDir.resolve(name)).buildFileName = "${name}.gradle.kts"
    }
    includeProject("documentation")
    includeProject("jf-api", mavenized = true, modular = true)
    includeProject("jf-engine", modular = false, mavenized = true)
    includeProject("platform-tests")
    includeProject("jf-positional", true)
    includeProject("jf-computed", mavenized = isRelease)
}
"#,
        ),
        ("build.gradle.kts", "group = \"org.jf\"\n"),
        (
            "gradle/plugins/src/main/kotlin/jf.publishing-conventions.gradle.kts",
            "plugins { `maven-publish` }\npublishing { }\n",
        ),
        (
            "gradle/plugins/src/main/kotlin/jf.java-library-conventions.gradle.kts",
            r#"plugins { `java-library` }
if (project.isMavenized) {
    apply(plugin = "jf.publishing-conventions")
}
"#,
        ),
        (
            "jf-api/jf-api.gradle.kts",
            "plugins { id(\"jf.java-library-conventions\") }\n",
        ),
        (
            "jf-engine/jf-engine.gradle.kts",
            "plugins { id(\"jf.java-library-conventions\") }\ndependencies { api(project(\":jf-api\")) }\n",
        ),
        (
            "documentation/documentation.gradle.kts",
            "plugins { id(\"jf.java-library-conventions\") }\ndependencies { implementation(project(\":jf-api\")) }\n",
        ),
        (
            "platform-tests/platform-tests.gradle.kts",
            "plugins { id(\"jf.java-library-conventions\") }\n",
        ),
        // A positional or computed flag settles nothing: these publish.
        (
            "jf-positional/jf-positional.gradle.kts",
            "plugins { id(\"jf.java-library-conventions\") }\n",
        ),
        (
            "jf-computed/jf-computed.gradle.kts",
            "plugins { id(\"jf.java-library-conventions\") }\n",
        ),
    ]
}

#[test]
fn conditional_publishing_is_settled_by_the_settings_helper() {
    let out = run(&conditional_publishing_repo());
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(
        names,
        [
            "jf:jf-api",
            "jf:jf-computed",
            "jf:jf-engine",
            "jf:jf-positional"
        ]
    );
    for p in [":documentation", ":platform-tests"] {
        assert!(
            out.diagnostics
                .iter()
                .any(|d| d.message.starts_with(&format!("project {p}: "))
                    && d.message.contains("only under `if (project.isMavenized)`")
                    && d.message
                        .contains("leaves `mavenized` false (settings.gradle.kts#L")
                    && d.message.ends_with("; no publication")),
            "{p}: {:#?}",
            out.diagnostics
        );
    }
    // Unpublished projects keep their in-repo links.
    let d = one(&out, "documentation/documentation.gradle.kts", "jf:jf-api");
    assert!(matches!(d.target, Resolution::InternalResolved { .. }));
    assert_robust(&conditional_publishing_repo());
}

#[test]
fn unsettled_conditions_fall_back_to_the_project_name() {
    // The condition is not a helper flag: libraries keep publishing, a
    // benchmarks project does not, an unconditional route always wins.
    let out = run(&[
        (
            "settings.gradle.kts",
            "rootProject.name = \"c\"\ninclude(\":lib\", \":lib-benchmarks\", \":lib-test\", \":direct-benchmarks\")\n",
        ),
        ("build.gradle.kts", "group = \"io.c\"\n"),
        (
            "buildSrc/src/main/kotlin/c.publish.gradle.kts",
            "plugins { `maven-publish` }\n",
        ),
        (
            "buildSrc/src/main/kotlin/c.lib.gradle.kts",
            "if (System.getenv(\"RELEASE\") != null) {\n    apply(plugin = \"c.publish\")\n}\n",
        ),
        ("lib/build.gradle.kts", "plugins { id(\"c.lib\") }\n"),
        (
            "lib-benchmarks/build.gradle.kts",
            "plugins { id(\"c.lib\") }\n",
        ),
        ("lib-test/build.gradle.kts", "plugins { id(\"c.lib\") }\n"),
        (
            "direct-benchmarks/build.gradle.kts",
            "plugins { id(\"c.lib\"); id(\"c.publish\") }\n",
        ),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["c:direct-benchmarks", "c:lib", "c:lib-test"]);
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "project :lib-benchmarks: publishing is applied only under `if (System.getenv(\"RELEASE\")!=null)`, which is not evaluated"
    ));
}

#[test]
fn cross_project_dependency_blocks_reach_the_projects_they_configure() {
    // kotlinx.coroutines shape: the root adds the core module to every
    // other subproject, naming it through a build-logic constant.
    let spec = [
        (
            "settings.gradle.kts",
            "rootProject.name = \"kx\"\ninclude(\":kx-core\", \":kx-io\", \":kx-bom\")\n",
        ),
        (
            "build.gradle.kts",
            r#"allprojects {
    group = "org.kx"
    dependencies { "implementation"("org.all:everywhere:1") }
}
subprojects {
    dependencies { testImplementation("junit:junit:4.13") }
}
configure(subprojects.filter { !sourceless.contains(it.name) && it.name != coreModule }) {
    dependencies { add("api", project(":$coreModule")) }
}
configure(some(project(":kx-io"))) {
    dependencies { implementation("org.opaque:target:1") }
}
configure(listOf(project(":kx-io"))) {
    dependencies { implementation("org.listed:target:1") }
}
configure(someProjects) {
    dependencies { implementation("org.any:target:1") }
}
project(":kx-core") {
    dependencies { implementation("org.named:target:1") }
}
dependencies { implementation("org.root:own:1") }
"#,
        ),
        (
            "buildSrc/src/main/kotlin/Projects.kt",
            r#"val coreModule = "kx-core"
val sourceless = setOf("kx", "kx-bom")
fun local() { val shadow = "nope" }
"#,
        ),
        ("kx-core/build.gradle.kts", "\n"),
        ("kx-io/build.gradle.kts", "\n"),
        ("kx-bom/build.gradle.kts", "\n"),
    ];
    let out = run(&spec);
    let core = module(&out, "kx-core/build.gradle.kts");
    let on = |manifest: &str, coord: &str| deps(&out, manifest, coord).len();
    // The core reference resolves, sits on kx-io only (core and the
    // sourceless bom are filtered out) and cites the root script.
    let d = one(&out, "kx-io/build.gradle.kts", "org.kx:kx-core");
    assert_eq!(
        (d.scope, &d.target),
        (
            Scope::Compile,
            &Resolution::InternalResolved { module: core }
        )
    );
    assert_eq!(
        (d.provenance.path.as_str(), d.provenance.line),
        ("build.gradle.kts", Some(9))
    );
    assert_eq!(on("kx-core/build.gradle.kts", "org.kx:kx-core"), 0);
    assert_eq!(on("kx-bom/build.gradle.kts", "org.kx:kx-core"), 0);
    assert_eq!(on("build.gradle.kts", "org.kx:kx-core"), 0);
    // `subprojects {}` reaches every subproject but not the root;
    // `allprojects {}` reaches the root too.
    for m in ["kx-core", "kx-io", "kx-bom"] {
        let manifest = format!("{m}/build.gradle.kts");
        assert_eq!(on(&manifest, "junit:junit"), 1, "{m}");
        assert_eq!(on(&manifest, "org.all:everywhere"), 1, "{m}");
        assert_eq!(on(&manifest, "org.root:own"), 0, "{m}");
    }
    assert_eq!(on("build.gradle.kts", "junit:junit"), 0);
    assert_eq!(on("build.gradle.kts", "org.all:everywhere"), 1);
    assert_eq!(on("build.gradle.kts", "org.root:own"), 1);
    // An opaque `configure(...)` target can be any of them.
    assert_eq!(on("build.gradle.kts", "org.opaque:target"), 1);
    assert!(one(&out, "build.gradle.kts", "org.opaque:target").use_unknown);
    assert_eq!(on("kx-io/build.gradle.kts", "org.opaque:target"), 1);
    assert_eq!(on("build.gradle.kts", "org.listed:target"), 0);
    assert!(!one(&out, "kx-io/build.gradle.kts", "org.listed:target").use_unknown);
    // One that names its projects puts the row on them.
    for (m, want) in [("kx-core/", 1), ("kx-io/", 0), ("kx-bom/", 0), ("", 0)] {
        let manifest = format!("{m}build.gradle.kts");
        assert_eq!(on(&manifest, "org.named:target"), want, "{m}");
    }
    assert_robust(&spec);
}

/// The same when a function of the settings makes the projects, as in
/// kotlinx.coroutines: the filter goes by their names, and these are known.
#[test]
fn a_filter_counts_for_projects_that_a_function_of_the_settings_makes() {
    let settings = r#"rootProject.name = "kx"
fun module(path: String) {
    val i = path.lastIndexOf("/")
    val name = path.substring(i + 1)
    include(name)
    project(":$name").projectDir = file(path)
}
include("kx-core")
module("test-utils")
module("kx-bom")
module("integration/kx-io")
if (JavaVersion.current().isJava11Compatible()) {
    module("ui/kx-fx")
}
"#;
    let files = |settings: &str| {
        run(&[
            ("settings.gradle.kts", settings),
            (
                "build.gradle.kts",
                r#"allprojects { group = "org.kx" }
configure(subprojects.filter { !sourceless.contains(it.name) && it.name != testUtils }) {
    dependencies { add("testImplementation", project(":$testUtils")) }
}
configure(subprojects.filter { !sourceless.contains(it.name) && it.name != coreModule }) {
    dependencies { add("api", project(":$coreModule")) }
}
"#,
            ),
            (
                "buildSrc/src/main/kotlin/Projects.kt",
                "val coreModule = \"kx-core\"\nval testUtils = \"test-utils\"\nval sourceless = setOf(\"kx\", \"kx-bom\")\n",
            ),
            ("kx-core/build.gradle.kts", "\n"),
            ("test-utils/build.gradle.kts", "\n"),
            ("kx-bom/build.gradle.kts", "\n"),
            ("integration/kx-io/build.gradle.kts", "\n"),
            ("ui/kx-fx/build.gradle.kts", "\n"),
        ])
    };
    let on = |out: &ParseOutput, dir: &str| {
        let manifest = format!("{dir}/build.gradle.kts");
        ["org.kx:kx-core", "org.kx:test-utils"].map(|c| deps(out, &manifest, c).len())
    };
    let out = files(settings);
    for (dir, want) in [
        ("kx-core", [0, 1]),
        ("test-utils", [1, 0]),
        ("kx-bom", [0, 0]),
        ("integration/kx-io", [1, 1]),
        ("ui/kx-fx", [1, 1]),
    ] {
        assert_eq!(on(&out, dir), want, "{dir}");
    }
    // One that does something else too is not read by the filter, and is by the
    // rows, which leave it out as before.
    let more = settings.replace("file(path)\n", "file(path)\n    println(name)\n");
    let unread = files(&more);
    assert_eq!(on(&unread, "kx-bom"), [0, 0]);
    assert_eq!([&out, &unread].map(by_filter), [0, 1]);
}

/// A filter that is not read may let any project through, one with the name of
/// a test project too: its publication stays, and is told as open.
#[test]
fn a_publication_that_a_filter_leaves_open_stays_and_says_so() {
    // The names, and those that are noted as open.
    let run = |over: &str, body: &str| -> (Vec<String>, Vec<String>) {
        let root = format!("allprojects {{ group = \"g\" }}\nconfigure({over}) {{ {body} }}\n");
        let out = run(&[
            ("settings.gradle.kts", "include(\"a\", \"it-tests\")\n"),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
            ("it-tests/build.gradle.kts", "\n"),
        ]);
        assert!(pubs(&out).iter().all(|p| p.2 == Confidence::Inferred));
        let note = crate::model::publish_unknown::note(":");
        let said = out.diagnostics.iter();
        let said = said.filter_map(|d| d.message.strip_prefix(note.as_str()));
        let said = said.map(|p| format!("g:{p}")).collect();
        (pubs(&out).into_iter().map(|p| p.0).collect(), said)
    };
    let both: &[&str] = &["g:a", "g:it-tests"];
    let none: &[&str] = &[];
    for body in [
        "apply(plugin = \"maven-publish\")",
        "publishing { }",
        // The one that is open does not hide the one that is certain.
        "apply(plugin = \"maven-publish\"); publishing { }",
    ] {
        for (over, want, open) in [
            ("subprojects", both, none),
            ("subprojects.filter { it.name != \"x\" }", both, none),
            ("subprojects.filter { it.name != \"a\" }", &both[1..], none),
            ("subprojects.filter { it.name in some }", both, both),
            ("subprojects.filter { it.name !in q }", both, both),
            (
                "subprojects.filter { it.name != \"a\" && it.name !in q }",
                &both[1..],
                &both[1..],
            ),
            ("some", both, both),
        ] {
            let (all, said) = run(over, body);
            assert_eq!(
                (all.as_slice(), said.as_slice()),
                (&own(want)[..], &own(open)[..]),
                "{over} {body}"
            );
        }
    }
    // Under an `if` too, the filter is no reason to leave a project out that
    // the condition does not.
    let (all, _) = run("some", "if (q) { apply(plugin = \"maven-publish\") }");
    assert_eq!(all, ["g:a"]);
}

fn own(of: &[&str]) -> Vec<String> {
    of.iter().map(|s| s.to_string()).collect()
}

/// Two blocks publish: each project that one of them may let through.
#[test]
fn two_filters_that_publish_leave_out_what_both_leave_out_only() {
    let run = |one: &str, two: &str| -> Vec<String> {
        let make = "publications { create<MavenPublication>(\"m\") }";
        let block = |over: &str| format!("configure({over}) {{ publishing {{ {make} }} }}\n");
        let root = format!(
            "allprojects {{ group = \"g\" }}\n{}{}",
            block(one),
            block(two)
        );
        let out = run(&[
            ("settings.gradle.kts", "include(\"a\", \"b\")\n"),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ]);
        let open = |d: &&Diagnostic| d.message.starts_with(crate::model::publish_unknown::PREFIX);
        let open = out.diagnostics.iter().filter(open).count();
        let mut all: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
        all.push(open.to_string());
        all
    };
    let not = |n: &str| format!("subprojects.filter {{ it.name != \"{n}\" }}");
    let open = "subprojects.filter { q }";
    for (one, two, want) in [
        (not("a"), not("b"), "g:a g:b 0"),
        (not("a"), not("a"), "g:b 0"),
        (not("a"), "subprojects".into(), "g:a g:b 0"),
        ("subprojects".into(), not("a"), "g:a g:b 0"),
        ("subprojects".into(), open.into(), "g:a g:b 0"),
        (open.into(), "subprojects".into(), "g:a g:b 0"),
        (not("a"), open.into(), "g:a g:b 1"),
        (open.into(), not("a"), "g:a g:b 1"),
    ] {
        assert_eq!(run(&one, &two).join(" "), want, "{one}, {two}");
    }
}

/// Of more blocks than are read, one may publish any project.
#[test]
fn a_publishing_block_over_the_cap_may_publish_any_project() {
    let run = |blocks: usize| {
        let one = "configure(subprojects.filter { it.name != \"a\" }) { publishing { } }\n";
        let root = format!("allprojects {{ group = \"g\" }}\n{}", one.repeat(blocks));
        let out = run(&[
            ("settings.gradle.kts", "include(\"a\", \"b\")\n"),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ]);
        pubs(&out).len()
    };
    assert_eq!([run(1), run(64), run(65)], [1, 1, 2]);
}

/// The coordinate that a script gives itself is exact, and whether it is
/// published at all may not be.
#[test]
fn a_publication_that_a_filter_leaves_open_is_not_exact() {
    let run = |over: &str| {
        let root = format!("configure({over}) {{ apply(plugin = \"maven-publish\") }}\n");
        let own = "mavenPublishing { coordinates(\"g\", \"x\", \"1\") }\n";
        let own = format!("if (q) {{ {own} }}\n");
        let out = run(&[
            ("settings.gradle.kts", "include(\"a\")\n"),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", &own),
        ]);
        pubs(&out)[0].2
    };
    assert_eq!(run("subprojects"), Confidence::Exact);
    assert_eq!(run("some"), Confidence::Inferred);
}

/// How many declarations are noted as ones that a filter decides.
fn by_filter(out: &ParseOutput) -> usize {
    // A filter can be read as a condition.
    let by = ["a filter of the projects", "a condition"];
    let by = by.map(|by| format!("needs evaluation: {by} decides it"));
    let of = |d: &&Diagnostic| by.iter().any(|by| d.message.contains(by.as_str()));
    out.diagnostics.iter().filter(of).count()
}

/// A block for the projects that a filter lets through. One that is not read
/// can leave each of them out, so no row that it gives is certain.
#[test]
fn a_row_that_a_filter_decides_is_not_certain() {
    const PLAIN: &str = "include(\"a\", \"b\")\n";
    const LOOP: &str = "include(\"a\", \"b\")\nfor (n in all) project(n).projectDir = file(n)\n";
    let run = |settings: &str, over: &str| -> (usize, usize) {
        let root = format!(
            "configure({over}) {{\n    dependencies {{\n        add(\"api\", \"g:v:1\")\n        add(\"api\", \"g:n\")\n        add(\"api\", project(\":b\"))\n    }}\n}}\n"
        );
        let out = run(&[
            ("settings.gradle.kts", settings),
            ("build.gradle.kts", &root),
            (
                "buildSrc/src/main/kotlin/P.kt",
                "val it_is = \"a\"\nval no = \"x\"\nval has = setOf(\"a\")\nval not = setOf(\"x\", no)\nval part = setOf(\"x\", other())\nval more = setOf(\"x\", gone)\nval sum = setOf(\"x\") + has\n",
            ),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ]);
        let a = module(&out, "a/build.gradle.kts");
        let rows: Vec<&Dependency> = out.dependencies.iter().filter(|d| d.module == a).collect();
        let open = |d: &&&Dependency| d.constraint.as_ref().is_some_and(|c| !c.parsed);
        let open = rows.iter().filter(open).count();
        // Each is marked for the tools.
        let marked = rows.iter().filter(|d| d.use_unknown).count();
        assert_eq!(marked, 3 * open, "{over}");
        // The one with a version says it itself, the two others by a note.
        let notes = by_filter(&out);
        assert!(
            // The rows can know more than the filter of what is applied.
            open == 0 || (open, notes) == (1, 4),
            "{over}: {open} {notes} {:#?}",
            out.diagnostics
        );
        (rows.len(), open)
    };
    for (over, plain, by_loop) in [
        ("subprojects", (3, 0), (3, 0)),
        ("allprojects", (3, 0), (3, 0)),
        // These are read; the name of a project counts.
        ("subprojects.filter { it.name != \"x\" }", (3, 0), (3, 1)),
        ("subprojects.filter { it.name != \"a\" }", (0, 0), (3, 1)),
        ("subprojects.filter { it.name != it_is }", (0, 0), (3, 1)),
        ("subprojects.filter { it.name != no }", (3, 0), (3, 1)),
        ("subprojects.filter { it.name !in has }", (0, 0), (3, 1)),
        ("subprojects.filter { it.name !in not }", (3, 0), (3, 1)),
        (
            "subprojects.filter { !not.contains(it.name) && it.name != no }",
            (3, 0),
            (3, 1),
        ),
        // A name or a part of a list that is not known.
        ("subprojects.filter { it.name != gone }", (3, 1), (3, 1)),
        ("subprojects.filter { it.name !in gone }", (3, 1), (3, 1)),
        ("subprojects.filter { it.name !in part }", (3, 1), (3, 1)),
        ("subprojects.filter { it.name !in more }", (3, 1), (3, 1)),
        ("subprojects.filter { it.name !in sum }", (3, 1), (3, 1)),
        // The filter turned round.
        ("subprojects.filter { it.name == \"x\" }", (0, 0), (3, 1)),
        ("subprojects.filter { it.name in not }", (0, 0), (3, 1)),
        (
            "subprojects.filter { not.contains(it.name) }",
            (0, 0),
            (3, 1),
        ),
        ("subprojects.filterNot { it.name != \"x\" }", (0, 0), (3, 1)),
        ("subprojects.filterNot { it.name == \"x\" }", (3, 0), (3, 1)),
        // Others that are not read.
        (
            "subprojects.filter { it.name != \"x\" || q }",
            (3, 0),
            (3, 1),
        ),
        (
            "subprojects.filter { it.name != \"x\" && q }",
            (3, 1),
            (3, 1),
        ),
        ("subprojects.filter { it.path != \":x\" }", (3, 0), (3, 1)),
        (
            "subprojects.filter { it.name != \"x\" }.filter { q }",
            (3, 1),
            (3, 1),
        ),
        (
            "subprojects.filter { it.name != \"a\" }.filter { q }",
            (0, 0),
            (3, 1),
        ),
        // As Groovy has it.
        ("subprojects.findAll { it.name != \"x\" }", (3, 0), (3, 1)),
        ("subprojects.findAll { it.name != \"a\" }", (0, 0), (3, 1)),
        ("subprojects.findAll { q }", (3, 1), (3, 1)),
        ("subprojects - project(\":x\")", (3, 0), (3, 1)),
        ("subprojects - project(\":a\")", (0, 0), (3, 1)),
        (
            "subprojects - project(\":x\") - project(\"a\")",
            (0, 0),
            (3, 1),
        ),
        ("subprojects - project(\":$x\")", (3, 1), (3, 1)),
        ("subprojects - listOf(project(\":a\"))", (0, 0), (3, 1)),
    ] {
        assert_eq!(run(PLAIN, over), plain, "{over}");
        assert_eq!(run(LOOP, over), by_loop, "{over}, by a loop");
    }
}

/// `allprojects` has the root too, and a filter counts for it.
#[test]
fn a_filter_counts_for_the_root_of_all_projects() {
    let run = |name: &str| {
        let root = format!(
            "configure(allprojects.filter {{ it.name != \"{name}\" }}) {{\n    dependencies {{ add(\"api\", \"g:v:1\") }}\n}}\n"
        );
        let out = run(&[
            (
                "settings.gradle.kts",
                "rootProject.name = \"r\"\ninclude(\"a\")\n",
            ),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
        ]);
        ["build.gradle.kts", "a/build.gradle.kts"].map(|m| deps(&out, m, "g:v").len())
    };
    assert_eq!([run("r"), run("a"), run("x")], [[0, 1], [1, 0], [1, 1]]);
}

/// The rows of `g:v` by the folder of the project, with `?` for one that is
/// marked, and how many declarations are noted as open.
fn given(spec: &[(&str, &str)]) -> (String, usize) {
    let out = run(spec);
    let mut all: Vec<String> = Vec::new();
    for d in out
        .dependencies
        .iter()
        .filter(|d| d.coordinate.name == "g:v")
    {
        let at = &out.modules[d.module.0 as usize].path;
        let at = if at.is_empty() { "." } else { at };
        assert_eq!(
            d.use_unknown,
            d.constraint.as_ref().is_some_and(|c| !c.parsed)
        );
        all.push(format!("{at}{}", if d.use_unknown { "?" } else { "" }));
    }
    all.sort_by(|a, b| a.trim_end_matches('?').cmp(b.trim_end_matches('?')));
    (all.join(" "), by_filter(&out))
}

const DEP: &str = "dependencies { add(\"api\", \"g:v:1\") }";

/// The projects of `configure(x)` are not known when `x` is not read: each can
/// be one, and none is for certain.
#[test]
fn a_receiver_that_is_not_read_gives_no_project_a_certain_row() {
    let run = |root: &str| {
        given(&[
            ("settings.gradle.kts", "include(\"a\", \"b\")\n"),
            ("build.gradle.kts", root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ])
        .0
    };
    let any = ".? a? b?";
    for (head, want) in [
        ("val x = subprojects.filter { q }\nconfigure(x)", "a? b?"),
        (
            "val x = subprojects.filter { it.name != \"a\" }\nconfigure(x)",
            "b",
        ),
        (
            "val x = subprojects.filter { it.name.endsWith(\"b\") }\nconfigure(x)",
            "b",
        ),
        ("val x = listOf(project(\":a\"))\nconfigure(x)", "a"),
        // One that is given twice, or is changed.
        (
            "var x = listOf(project(\":a\"))\nx = subprojects\nconfigure(x)",
            any,
        ),
        (
            "val x = listOf(project(\":a\"))\nx.add(y)\nconfigure(x)",
            any,
        ),
        ("if (q) { x = subprojects }\nconfigure(x)", any),
        ("configure(listOf(project(\":a\")))", "a"),
        ("configure(project(\":a\"))", "a"),
        ("configure(rootProject)", "."),
        ("rootProject.configure(x)", any),
        ("subprojects { configure(x)", any),
        // Something else than projects.
        ("extensions.configure(X::class)", "."),
        ("tasks.configure(x)", "."),
        ("subprojects { tasks.y.configure", "a b"),
        ("x.configure", "."),
        ("configure<X>", "."),
        // An inner one that is read counts.
        ("configure(x) { subprojects", any),
    ] {
        let own = usize::from(head.contains("filter {") || head.contains("if (q)"));
        let close = "}".repeat(head.matches(" { ").count() - own);
        let root = format!("{head} {{ {DEP} }}{close}\n");
        assert_eq!(run(&root), want, "{root}");
    }
}

/// `subprojects` in a block for `project(":x")` are those of that project.
#[test]
fn the_subprojects_of_another_project_are_those_below_it() {
    let run = |settings: &str, root: &str| {
        given(&[
            ("settings.gradle.kts", settings),
            ("build.gradle.kts", root),
            ("x/build.gradle.kts", "\n"),
            ("x/a/build.gradle.kts", "\n"),
            ("x/a/b/build.gradle.kts", "\n"),
            ("xa/build.gradle.kts", "\n"),
        ])
        .0
    };
    let plain = "include(\"x:a:b\", \"xa\")\n";
    for (block, want) in [
        ("subprojects { D }", "x x/a x/a/b xa"),
        ("project(\":x\") { subprojects { D } }", "x/a x/a/b"),
        ("project(\"x\") { subprojects { D } }", "x/a x/a/b"),
        ("project(\":x\") { allprojects { D } }", "x x/a x/a/b"),
        (
            "project(\":x\") { configure(subprojects) { D } }",
            "x/a x/a/b",
        ),
        (
            "project(\":x\") { configure(subprojects.filter { it.name != \"a\" }) { D } }",
            "x/a/b",
        ),
        ("project(\":x\").subprojects { D }", "x/a x/a/b"),
        ("project(\":x\").allprojects { D }", "x x/a x/a/b"),
        ("project(\":x:a\") { subprojects { D } }", "x/a/b"),
        ("project(\":\") { subprojects { D } }", "x x/a x/a/b xa"),
        ("rootProject.subprojects { D }", "x x/a x/a/b xa"),
        ("rootProject.allprojects { D }", ". x x/a x/a/b xa"),
        ("project.subprojects { D }", "x x/a x/a/b xa"),
        // None of the projects: the root has it as one that is open.
        ("project(\":xa\") { subprojects { D } }", ".?"),
        // Which project it is is not known.
        (
            "project(\":$x\") { subprojects { D } }",
            ".? x? x/a? x/a/b? xa?",
        ),
        ("project(x) { subprojects { D } }", ".? x? x/a? x/a/b? xa?"),
        (
            "project(\":$x\").subprojects { D }",
            ".? x? x/a? x/a/b? xa?",
        ),
        ("parent.subprojects { D }", ".? x? x/a? x/a/b? xa?"),
        ("it.project.subprojects { D }", ".? x? x/a? x/a/b? xa?"),
        ("subprojects { subprojects { D } }", "x? x/a? x/a/b? xa?"),
    ] {
        assert_eq!(run(plain, &block.replace('D', DEP)), want, "{block}");
    }
    // The projects are not known.
    let moves = format!("{plain}for (n in all) project(n).projectDir = file(n)\n");
    let block = format!("project(\":x\") {{ subprojects {{ {DEP} }} }}");
    assert_eq!(run(&moves, &block), "x/a? x/a/b?");
}

/// The path of a project that has `test` in it names no source set.
#[test]
fn the_subprojects_of_a_test_project_have_their_own_scope() {
    let root = format!("project(\":it-tests\") {{ subprojects {{ {DEP} }} }}\n");
    let out = run(&[
        ("settings.gradle.kts", "include(\"it-tests:a\")\n"),
        ("build.gradle.kts", &root),
        ("it-tests/a/build.gradle.kts", "\n"),
    ]);
    let d = one(&out, "it-tests/a/build.gradle.kts", "g:v");
    assert_eq!(d.scope, Scope::Compile);
}

/// A plugin that is applied there reaches the same projects.
#[test]
fn a_plugin_for_the_subprojects_of_another_project_reaches_those_only() {
    let run = |of: &str| {
        let root = format!(
            "allprojects {{ group = \"g\" }}\nproject(\":x\") {{ {of} {{ apply(plugin = \"conv\"); apply(plugin = \"maven-publish\") }} }}\n"
        );
        let spec = [
            ("settings.gradle.kts", "include(\"x:a\", \"y\")\n"),
            ("build.gradle.kts", root.as_str()),
            ("buildSrc/src/main/kotlin/conv.gradle.kts", DEP),
            ("x/build.gradle.kts", "\n"),
            ("x/a/build.gradle.kts", "\n"),
            ("y/build.gradle.kts", "\n"),
        ];
        let all = pubs(&super::tests::run(&spec));
        let all: Vec<String> = all.into_iter().map(|p| p.0).collect();
        (given(&spec).0, all.join(" "))
    };
    let want = |a: &str, b: &str| (a.to_string(), b.to_string());
    assert_eq!(run("subprojects"), want("x/a", "g:a"));
    assert_eq!(run("allprojects"), want("x x/a", "g:a g:x"));
}

/// The projects that a head takes out are read only when each term is
/// `- project("...")`; and when it leaves none, no project has a certain row.
#[test]
fn a_head_that_takes_projects_out_is_read_as_a_whole() {
    let run = |head: &str| {
        let root = format!("configure({head}) {{ {DEP} }}\n");
        given(&[
            (
                "settings.gradle.kts",
                "rootProject.name = \"r\"\ninclude(\"a\", \"b\")\n",
            ),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ])
        .0
    };
    for (head, want) in [
        ("subprojects - project(\":a\")", "b"),
        ("subprojects - project(\":a\") - project(\":b\")", "a? b?"),
        ("allprojects - project(\":a\") - project(\":b\")", "."),
        ("allprojects - project(\":\") - project(\":b\")", "a"),
        (
            "subprojects.filter { it.name != \"a\" && it.name != \"b\" }",
            ".?",
        ),
        ("subprojects + project(\":a\")", "a b"),
        ("subprojects * project(\":a\")", ".? a? b?"),
        ("subprojects - project(\":a\") + project(\":a\")", "b"),
        ("subprojects - rootProject(\":a\")", "a b"),
        ("subprojects - project(\":a\").subprojects", "a? b?"),
    ] {
        assert_eq!(run(head), want, "{head}");
    }
}

/// What is behind the cap of a head can turn the filter round.
#[test]
fn a_filter_over_the_cap_of_the_head_rules_nothing_out() {
    let run = |terms: usize, last: &str| {
        // Seven tokens each: `it.name != "x" &&`.
        let more = "it.name != \"x\" && ".repeat(terms);
        let root = format!(
            "configure(subprojects.filter {{ it.name != \"a\" && {more}{last} }}) {{ {DEP} }}\n"
        );
        given(&[
            ("settings.gradle.kts", "include(\"a\", \"b\")\n"),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ])
        .0
    };
    assert_eq!(run(8, "it.name != \"y\""), "b");
    assert_eq!(run(8, "it.name != \"y\" || q"), "a? b");
    // The root is asked for as a project that may be there.
    assert_eq!(run(80, "it.name != \"y\""), ".? a? b?");
    assert_eq!(run(80, "it.name != \"y\" || q"), ".? a? b?");
}

/// A name is that of each project that has it.
#[test]
fn a_filter_rules_out_each_project_of_the_name() {
    let run = |head: &str| {
        let root = format!("configure({head}) {{ {DEP} }}\n");
        given(&[
            ("settings.gradle.kts", "include(\"x:a\", \"y:a\")\n"),
            ("build.gradle.kts", &root),
            ("x/build.gradle.kts", "\n"),
            ("x/a/build.gradle.kts", "\n"),
            ("y/build.gradle.kts", "\n"),
            ("y/a/build.gradle.kts", "\n"),
        ])
        .0
    };
    assert_eq!(run("subprojects.filter { it.name != \"a\" }"), "x y");
    assert_eq!(run("subprojects - project(\":x:a\")"), "x y y/a");
}

/// A settings script that gives its projects other names, in a way that is not
/// read: no name is known, so a filter by name rules none out and lets none in
/// for certain. The settings say so.
#[test]
fn a_name_that_the_settings_may_change_is_not_known() {
    let run = |settings: &str, root: &str| {
        let spec = [
            ("settings.gradle.kts", settings),
            ("build.gradle.kts", root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ];
        let out = super::tests::run(&spec);
        let told = |d: &&Diagnostic| {
            d.message.contains("may give projects other names")
                && d.provenance.path == "settings.gradle.kts"
                && d.provenance.line.is_some()
        };
        let told = out.diagnostics.iter().filter(told).count();
        assert!(told < 2);
        format!("{} {told}", given(&spec).0)
    };
    let top = "rootProject.name = \"r\"\ninclude(\"a\", \"b\")\n";
    let by_name = format!("configure(subprojects.filter {{ it.name != \"a\" }}) {{ {DEP} }}\n");
    let by_path = format!("configure(subprojects - project(\":a\")) {{ {DEP} }}\n");
    let all = format!("subprojects {{ {DEP} }}\n");
    for (line, name, path) in [
        ("", "b 0", "b 0"),
        // These are read.
        ("project(\":b\").name = \"c\"", "b 0", "b 0"),
        ("project(\":b\").name = \"a\"", ".? 0", ".? a 0"),
        ("project(\":a\").name = \"c\"", "a b 0", "a? b 0"),
        (
            "for (p in rootProject.children) p.name = \"x-${p.name}\"",
            "a? b? 1",
            "a? b? 1",
        ),
        (
            "rootProject.children.forEach { it.name = \"x-\" + it.name }",
            "a? b? 1",
            "a? b? 1",
        ),
        (
            "rootProject.children.forEach { p -> p.setName(\"x\") }",
            "a? b? 1",
            "a? b? 1",
        ),
        ("project(\":a\").setName(\"c\")", "a? b? 1", "a? b? 1"),
        ("findProject(\":a\")?.name = \"c\"", "a? b? 1", "a? b? 1"),
        ("findProject(\":a\")!!.name = \"c\"", "a? b? 1", "a? b? 1"),
        ("project(\":a\").name = \"x-$y\"", "a? b? 1", "a? b? 1"),
        ("project(\":a\").name = \"x-\" + y", "a? b? 1", "a? b? 1"),
        ("if (q) project(\":a\").name = \"c\"", "a? b? 1", "a? b? 1"),
        (
            "if (q) { project(\":a\").name = \"c\" }",
            "a? b? 1",
            "a? b? 1",
        ),
        (
            "if (q) f() else project(\":a\").name = \"c\"",
            "a? b? 1",
            "a? b? 1",
        ),
        (
            "if (q) return\nproject(\":a\").name = \"c\"",
            "a? b? 1",
            "a? b? 1",
        ),
        ("p.setProperty(\"name\", \"c\")", "a? b? 1", "a? b? 1"),
        ("p[\"name\"] = \"c\"", "a? b? 1", "a? b? 1"),
        ("println(\"name\")", "b 0", "b 0"),
        (
            "project(\":a\").apply { name = \"c\" }",
            "a? b? 1",
            "a? b? 1",
        ),
        (
            "with(project(\":a\")) { name = \"c\" }",
            "a? b? 1",
            "a? b? 1",
        ),
        // The name that it has.
        ("findProject(\":a\")?.name = \"a\"", "b 0", "b 0"),
        ("if (q) project(\"x:a\").name = \"a\"", ".? b 0", ".? b 0"),
        (
            "findProject(\":a\")?.name = \"a\" + x",
            "a? b? 1",
            "a? b? 1",
        ),
        ("findProject(\":$a\")?.name = \"$a\"", "a? b? 1", "a? b? 1"),
        ("f(\":a\").name = \"a\"", "a? b? 1", "a? b? 1"),
        // Names of other things, and that of the root.
        ("rootProject.setName(\"s\")", "b 0", "b 0"),
        ("rootProject.apply { name = \"s\" }", "b 0", "b 0"),
        ("if (rootProject.name == \"r\") println()", "b 0", "b 0"),
        ("val name = \"c\"", "b 0", "b 0"),
        ("var name = \"c\"\nname = \"d\"", "b 0", "b 0"),
        (
            "var name = \"c\"\nif (q) {\n    name = \"d\"\n}",
            "b 0",
            "b 0",
        ),
        ("pluginManagement { x { name = \"c\" } }", "b 0", "b 0"),
        ("f(name = \"c\")", "b 0", "b 0"),
        ("f(x, name = \"c\")", "b 0", "b 0"),
        (
            "pluginManagement { repositories { maven { name = \"c\"; url = uri(\"u\") } } }",
            "b 0",
            "b 0",
        ),
        (
            "dependencyResolutionManagement { repositories { mavenCentral().name = \"c\"; maven { setName(\"d\") } } }",
            "b 0",
            "b 0",
        ),
        ("includeBuild(\"c\") { name = \"d\" }", "b 0", "b 0"),
    ] {
        let settings = format!("{top}{line}\n");
        assert_eq!(run(&settings, &by_name), name, "{line}");
        assert_eq!(run(&settings, &by_path), path, "{line}");
        let told = &name[name.len() - 1..];
        // One that is asked for need not be there.
        let more = ["x:a", "else "].iter().any(|w| line.contains(w));
        let root = if more { ".? " } else { "" };
        assert_eq!(run(&settings, &all), format!("{root}a b {told}"), "{line}");
    }
}

/// A project that has another name has another path, and those below it do not.
#[test]
fn a_path_is_that_of_the_new_name() {
    let run = |root: &str| {
        given(&[
            (
                "settings.gradle.kts",
                "include(\"a:b\", \"c\")\nproject(\":a\").name = \"z\"\n",
            ),
            ("build.gradle.kts", &root.replace('D', DEP)),
            ("a/build.gradle.kts", "\n"),
            ("a/b/build.gradle.kts", "\n"),
            ("c/build.gradle.kts", "\n"),
        ])
        .0
    };
    assert_eq!(
        run("configure(subprojects - project(\":z\")) { D }"),
        "a/b c"
    );
    assert_eq!(
        run("configure(subprojects - project(\":a:b\")) { D }"),
        "a c"
    );
    assert_eq!(run("project(\":z\") { subprojects { D } }"), ".? a/b");
    // Gradle gives it to `a/b` too.
    assert_eq!(run("project(\":z\") { allprojects { D } }"), "a");
}

/// Another script that the settings run may do the same.
#[test]
fn a_name_that_an_applied_script_may_change_is_not_known() {
    let run = |other: &str| {
        let root = format!("configure(subprojects.filter {{ it.name != \"a\" }}) {{ {DEP} }}\n");
        given(&[
            (
                "settings.gradle",
                "include 'a', 'b'\napply from: 'more.gradle'\n",
            ),
            ("more.gradle", other),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
            ("b/build.gradle.kts", "\n"),
        ])
        .0
    };
    assert_eq!(run("println 'x'\n"), "b");
    assert_eq!(
        run("rootProject.children.each { it.name = 'x' }\n"),
        "a? b?"
    );
    assert_eq!(
        run("rootProject.children.each { it.setName 'x' }\n"),
        "a? b?"
    );
}

/// What a project publishes has its name.
#[test]
fn an_artifact_of_a_name_that_is_not_known_is_a_guess() {
    let run = |line: &str| {
        let out = run(&[
            ("settings.gradle.kts", &format!("include(\"a\")\n{line}\n")),
            ("build.gradle.kts", "allprojects { group = \"g\" }\n"),
            ("a/build.gradle.kts", "plugins { `maven-publish` }\n"),
        ]);
        let guess = crate::model::computed_name::note("g:*");
        out.diagnostics
            .iter()
            .filter(|d| d.message == guess)
            .count()
    };
    assert_eq!(run(""), 0);
    assert_eq!(
        run("rootProject.children.forEach { it.name = \"x-${it.name}\" }"),
        1
    );
}

/// The name of a root project that the settings do not give is that of the
/// folder of the checkout.
#[test]
fn the_name_of_the_root_is_known_when_the_settings_give_it() {
    let run = |settings: &str| {
        let root = format!("configure(allprojects.filter {{ it.name != \"r\" }}) {{ {DEP} }}\n");
        given(&[
            ("settings.gradle.kts", settings),
            ("build.gradle.kts", &root),
            ("a/build.gradle.kts", "\n"),
        ])
        .0
    };
    assert_eq!(run("rootProject.name = \"r\"\ninclude(\"a\")\n"), "a");
    assert_eq!(run("rootProject.name = \"s\"\ninclude(\"a\")\n"), ". a");
    assert_eq!(run("rootProject.name = q\ninclude(\"a\")\n"), ".? a");
    assert_eq!(run("rootProject.setName(\"r\")\ninclude(\"a\")\n"), "a");
    assert_eq!(run("include(\"a\")\n"), ".? a");
}

#[test]
fn cross_project_blocks_with_no_reachable_project_stay_on_the_root() {
    let out = run(&[
        ("settings.gradle.kts", "rootProject.name = \"solo\"\n"),
        (
            "build.gradle.kts",
            "subprojects {\n    dependencies { implementation(\"org.x:y:1\") }\n}\ndependencies {\n    implementation(project(\":$shadow\"))\n    implementation(project(\":$shared\"))\n}\n",
        ),
        (
            "buildSrc/src/main/kotlin/A.kt",
            "val shared = \"a\"\nfun f() { val shadow = \"nope\" }\n",
        ),
        ("buildSrc/src/main/kotlin/B.kt", "val shared = \"b\"\n"),
    ]);
    assert_eq!(deps(&out, "build.gradle.kts", "org.x:y").len(), 1);
    // Only top-level constants with one value resolve: `shadow` is a
    // function local, and `shared` has two conflicting values.
    for name in ["shadow", "shared"] {
        let raw = format!("project(\":${name}\")");
        let d = out
            .dependencies
            .iter()
            .find(|d| d.raw_name == raw)
            .unwrap_or_else(|| panic!("{raw}: {:#?}", out.dependencies));
        assert_eq!(
            d.target,
            Resolution::Unresolved {
                reason: format!("project path needs evaluation: ${{{name}}}")
            }
        );
    }
}

#[test]
fn publishing_filters_rule_out_literal_name_sets() {
    // kotlinx.coroutines shape: `configure(subprojects.filter { ... })`
    // applies the publishing convention, minus a literal build-logic set.
    let spec = [
        (
            "settings.gradle.kts",
            "rootProject.name = \"kx\"\ninclude(\":kx-core\", \":kx-test\", \":test-utils\", \":benchmarks\", \":other\")\n",
        ),
        (
            "build.gradle.kts",
            r#"allprojects { group = "org.kx" }
configure(subprojects.filter {
    !unpublished.contains(it.name) && it.name != coreModule && it.name != "other"
}) {
    apply(plugin = "pub-conventions")
}
"#,
        ),
        (
            "buildSrc/src/main/kotlin/Projects.kt",
            r#"val coreModule = "kx-core"
val testUtilsModule = "test-utils"
// Not published
val unpublished = setOf("kx", "benchmarks", testUtilsModule)
"#,
        ),
        (
            "buildSrc/src/main/kotlin/pub-conventions.gradle.kts",
            "plugins { id(\"maven-publish\") }\n",
        ),
        // The core module applies the convention itself.
        (
            "kx-core/build.gradle.kts",
            "plugins { id(\"pub-conventions\") }\n",
        ),
        (
            "kx-test/build.gradle.kts",
            "dependencies { api(project(\":kx-core\")) }\n",
        ),
        (
            "test-utils/build.gradle.kts",
            "dependencies { api(project(\":kx-core\")) }\n",
        ),
        (
            "benchmarks/build.gradle.kts",
            "dependencies { implementation(project(\":kx-core\")) }\n",
        ),
        ("other/build.gradle.kts", "\n"),
    ];
    let out = run(&spec);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["org.kx:kx-core", "org.kx:kx-test"]);
    // (`benchmarks/` is an example-role directory and never publishes.)
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "project :test-utils: listed in the build-logic name set `unpublished`"
    ));
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "project :other: excluded by name"
    ));
    // An `||` makes the filter opaque: nothing is ruled out.
    let mut opaque = spec.to_vec();
    opaque[1].1 = "allprojects { group = \"org.kx\" }\nconfigure(subprojects.filter { !unpublished.contains(it.name) || it.name == \"x\" }) {\n    apply(plugin = \"pub-conventions\")\n}\n";
    let names: Vec<String> = pubs(&run(&opaque)).into_iter().map(|p| p.0).collect();
    assert_eq!(
        names,
        [
            "org.kx:kx-core",
            "org.kx:kx-test",
            "org.kx:other",
            "org.kx:test-utils"
        ]
    );
    assert_robust(&spec);
}

const DEPLOY_SKIP_PARENT: &str = r#"<project>
  <groupId>org.r</groupId>
  <artifactId>demos</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <properties>
    <maven.deploy.skip>true</maven.deploy.skip>
  </properties>
  <modules>
    <module>snippets</module>
    <module>shipped</module>
  </modules>
</project>
"#;

#[test]
fn maven_deploy_skip_keeps_modules_unpublished() {
    let child = |a: &str, extra: &str| {
        format!(
            "<project>\n  <parent><groupId>org.r</groupId><artifactId>demos</artifactId><version>1.0</version></parent>\n  <artifactId>{a}</artifactId>\n  {extra}\n</project>\n"
        )
    };
    let snippets = child("snippets", "");
    let shipped = child(
        "shipped",
        "<properties><maven.deploy.skip>false</maven.deploy.skip></properties>",
    );
    let out = run(&[
        ("demos/pom.xml", DEPLOY_SKIP_PARENT),
        ("demos/snippets/pom.xml", &snippets),
        ("demos/shipped/pom.xml", &shipped),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["org.r:shipped"]);
    // A deployer that is not maven-deploy-plugin may ignore the property.
    let staged = DEPLOY_SKIP_PARENT.replace(
        "</modules>",
        "</modules>\n  <build><plugins><plugin><groupId>org.sonatype.central</groupId><artifactId>central-publishing-maven-plugin</artifactId></plugin></plugins></build>",
    );
    let out2 = run(&[
        ("demos/pom.xml", &staged),
        ("demos/snippets/pom.xml", &snippets),
    ]);
    assert_eq!(pubs(&out2).len(), 2);
    let skipped = out
        .diagnostics
        .iter()
        .filter(|d| {
            d.message.starts_with("maven.deploy.skip is true")
                && d.message.ends_with("; no publication")
        })
        .map(|d| d.provenance.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(skipped, ["demos/pom.xml", "demos/snippets/pom.xml"]);
}

#[test]
fn computed_add_configurations_are_kept_as_other() {
    let out = run(&[
        ("settings.gradle.kts", "rootProject.name = \"a\"\n"),
        (
            "build.gradle.kts",
            "dependencies {\n  add(\"implementation\", \"g:lit:1\")\n  add(runtimeOnly.name, \"g:computed:1\")\n  addProvider(\"testRuntimeOnly\", \"g:prov:1\")\n}\n",
        ),
    ]);
    assert_eq!(one(&out, "build.gradle.kts", "g:lit").scope, Scope::Compile);
    assert_eq!(
        one(&out, "build.gradle.kts", "g:computed").scope,
        Scope::Other
    );
    assert_eq!(one(&out, "build.gradle.kts", "g:prov").scope, Scope::Test);
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "configuration \"<computed: runtimeOnly.name>\""
    ));
}

#[test]
fn project_names_that_look_unpublished() {
    for n in [
        "documentation",
        "jupiter-tests",
        "lib-benchmarks",
        "my_samples",
        "x.jmh",
        "docs",
    ] {
        assert!(gradle::looks_unpublished(n), "{n}");
    }
    for n in [
        "kotlinx-coroutines-test",
        "tokio-test",
        "junit-platform-testkit",
        "testing",
        "lib",
    ] {
        assert!(!gradle::looks_unpublished(n), "{n}");
    }
}

#[test]
fn gradle_task_groups_are_not_project_groups() {
    // caffeine: convention plugins set task groups inside element-scoped
    // blocks (`tasks.withType<T>().configureEach { group = "PMD" }`); the
    // project group comes from `base`'s `if (project != rootProject)`.
    let out = run(&[
        (
            "settings.gradle.kts",
            "rootProject.name = \"c\"\ninclude(\"caffeine\", \"jcache\")\n",
        ),
        ("build.gradle.kts", "plugins { `maven-publish` }\n"),
        (
            "gradle/plugins/build.gradle.kts",
            "plugins { `kotlin-dsl` }\n",
        ),
        (
            "gradle/plugins/src/main/kotlin/pmd.c.gradle.kts",
            "plugins { pmd }\ntasks.register(\"pmd\") {\n  group = \"PMD\"\n}\n\
             tasks.withType<Pmd>().configureEach {\n  group = \"PMD\"\n  version = \"9\"\n}\n",
        ),
        (
            "gradle/plugins/src/main/kotlin/jmh.c.gradle.kts",
            "tasks.withType<JmhTask>().configureEach {\n  group = \"Benchmarks\"\n}\n",
        ),
        (
            "gradle/plugins/src/main/kotlin/base.c.gradle.kts",
            "if (project != rootProject) {\n  group = \"com.github.c\"\n}\n",
        ),
        (
            "gradle/plugins/src/main/kotlin/lib.c.gradle.kts",
            "plugins {\n  `java-library`\n  `maven-publish`\n  id(\"pmd.c\")\n  id(\"jmh.c\")\n  id(\"base.c\")\n}\npublishing { }\n",
        ),
        ("caffeine/build.gradle.kts", "plugins { id(\"lib.c\") }\n"),
        ("jcache/build.gradle.kts", "plugins { id(\"lib.c\") }\n"),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["com.github.c:caffeine", "com.github.c:jcache"]);
    assert!(
        pubs(&out).iter().all(|p| p.1.is_none()),
        "task version leaked"
    );

    // kafka: `configure(checkstyleMain) { group = 'Verification' }` inside
    // `subprojects {}` configures a task; `configure(javaProjects)` names
    // projects and still sets the group.
    let out = run(&[
        ("settings.gradle", "include 'clients', 'server'\n"),
        (
            "build.gradle",
            "subprojects {\n  apply plugin: 'maven-publish'\n  configure(checkstyleMain) {\n    group = 'Verification'\n  }\n  group = 'org.apache.k'\n}\n",
        ),
        ("clients/build.gradle", "plugins { id 'java-library' }\n"),
        ("server/build.gradle", "plugins { id 'java-library' }\n"),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["org.apache.k:clients", "org.apache.k:server"]);
    let out = run(&[
        ("settings.gradle", "include 'a'\n"),
        (
            "build.gradle",
            "def javaProjects = subprojects\nconfigure(javaProjects) {\n  apply plugin: 'maven-publish'\n  group = 'io.j'\n}\n",
        ),
        ("a/build.gradle", "plugins { id 'java-library' }\n"),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["io.j:a"]);

    // A group no Maven id can have (a task group with a space) never
    // publishes, even when it is the only candidate.
    let out = run(&[
        ("settings.gradle", "include 'a'\n"),
        (
            "build.gradle",
            "subprojects {\n  apply plugin: 'maven-publish'\n  group = 'Coverage reports'\n}\n",
        ),
        ("a/build.gradle", "plugins { id 'java-library' }\n"),
    ]);
    assert!(pubs(&out).is_empty(), "{:?}", pubs(&out));
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "has no valid Maven coordinate"
    ));
}

#[test]
fn maven_tycho_units_do_not_publish() {
    // dbeaver-like: a Tycho build whose plugins, features and p2 update
    // site are POM modules. Only the parent (packaging pom) and a plain jar
    // are Maven artifacts; links between the modules still resolve.
    let parent = "<project><groupId>org.t</groupId><artifactId>t-parent</artifactId>\
        <version>1.0</version><packaging>pom</packaging>\
        <modules><module>plugin</module><module>feature</module><module>site</module>\
        <module>lib</module></modules></project>";
    let child = |a: &str, k: &str, deps: &str| {
        format!(
            "<project><parent><groupId>org.t</groupId><artifactId>t-parent</artifactId>\
             <version>1.0</version></parent><artifactId>{a}</artifactId>\
             <packaging>{k}</packaging>{deps}</project>"
        )
    };
    let plugin = child("org.t.core", "eclipse-plugin", "");
    let feature = child(
        "org.t.feature",
        " eclipse-feature ",
        "<dependencies><dependency><groupId>org.t</groupId>\
         <artifactId>org.t.core</artifactId><version>1.0</version></dependency></dependencies>",
    );
    let site = child("org.t.updateSite", "eclipse-repository", "");
    let lib = child("t-lib", "jar", "");
    let out = run(&[
        ("pom.xml", parent),
        ("plugin/pom.xml", &plugin),
        ("feature/pom.xml", &feature),
        ("site/pom.xml", &site),
        ("lib/pom.xml", &lib),
    ]);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["org.t:t-lib", "org.t:t-parent"]);
    assert!(has_diag(
        &out,
        DiagCode::UnevaluatedExpression,
        "packaging eclipse-repository is an Eclipse Tycho (p2) unit"
    ));
    let d = deps(&out, "feature/pom.xml", "org.t:org.t.core");
    assert!(
        matches!(d[0].target, Resolution::InternalResolved { .. }),
        "{:?}",
        d[0].target
    );
}

// ------------------------------------------------- citations name the fact

use crate::audit::assert_cites_name;

#[test]
fn gradle_publications_cite_the_line_that_names_the_artifact() {
    let spec = [
        (
            "settings.gradle.kts",
            r#"rootProject.name = "demo"
include(":core")
include(":ext")
fun module(path: String) {
    val name = path.substringAfterLast("/")
    include(name)
    project(":$name").projectDir = file(path)
}
module("integration/guava")
include(":old")
project(":old").name = "renamed"
projects {
    +"dsl-only"
}
"#,
        ),
        (
            "build.gradle.kts",
            r#"allprojects {
    group = "com.demo"
    version = "1.0"
}
subprojects {
    apply(plugin = "maven-publish")
}
"#,
        ),
        (
            "core/build.gradle.kts",
            r#"dependencies {
    api(
        "com.squareup.okio:okio:3.9.0"
    )
}
"#,
        ),
        (
            "ext/gradle.properties",
            "# artifact\nPOM_ARTIFACT_ID=demo-ext\n",
        ),
        (
            "ext/build.gradle.kts",
            "dependencies { api(project(\":core\")) }\n",
        ),
        (
            "integration/guava/build.gradle.kts",
            "base {\n    archivesName = \"demo-guava\"\n}\n",
        ),
        ("old/build.gradle.kts", "\n"),
        ("dsl-only/build.gradle.kts", "\n"),
    ];
    let out = run(&spec);
    let cite = |coord: &str| {
        let p = out
            .publications
            .iter()
            .find(|p| p.coordinate.name == coord)
            .unwrap_or_else(|| panic!("no {coord}: {:#?}", out.publications));
        (p.provenance.path.as_str(), p.provenance.line)
    };
    assert_eq!(cite("com.demo:core"), ("settings.gradle.kts", Some(2)));
    assert_eq!(
        cite("com.demo:demo-ext"),
        ("ext/gradle.properties", Some(2))
    );
    assert_eq!(
        cite("com.demo:demo-guava"),
        ("integration/guava/build.gradle.kts", Some(2))
    );
    assert_eq!(cite("com.demo:renamed"), ("settings.gradle.kts", Some(11)));
    assert_eq!(cite("com.demo:dsl-only"), ("settings.gradle.kts", Some(13)));
    // A call split over lines cites the notation, not `api(`.
    assert_eq!(
        one(&out, "core/build.gradle.kts", "com.squareup.okio:okio")
            .provenance
            .line,
        Some(3)
    );
    // 7 publications and dependencies, 6 modules (settings lines).
    assert_eq!(assert_cites_name(&spec, &out, |_, _| false), 13);
}

/// Two projects with the same leaf name, declared by a two-argument
/// helper (compose-multiplatform `html/`): each cites the line holding its
/// own directory, never the other project's line; a project that no line
/// tells apart stays file-only.
#[test]
fn gradle_shared_leaf_names_cite_their_own_settings_line() {
    let spec = [
        (
            "settings.gradle.kts",
            r#"rootProject.name = "web"
fun module(name: String, path: String) {
    include(name)
    project(name).projectDir = rootDir.resolve(path)
}
module(":html-core", "core")
module(":html-svg", "svg")
module(":html-core-eap", "eap/core")
module(":html-svg-eap", "eap/svg")
module(":runtime", "runtime")
module(":runtime-eap", "eap/runtime")
module(":serialization-eap", "eap/serialization")
"#,
        ),
        (
            "build.gradle.kts",
            "subprojects {\n    group = \"org.web\"\n    apply(plugin = \"maven-publish\")\n}\n",
        ),
        ("core/build.gradle.kts", "\n"),
        ("eap/core/build.gradle.kts", "\n"),
        ("svg/build.gradle.kts", "\n"),
        ("eap/svg/build.gradle.kts", "\n"),
        ("runtime/build.gradle.kts", "\n"),
        ("eap/runtime/build.gradle.kts", "\n"),
        ("eap/serialization/build.gradle.kts", "\n"),
    ];
    let out = run(&spec);
    let cites: std::collections::BTreeMap<&str, Option<u32>> = out
        .publications
        .iter()
        .map(|p| {
            (
                out.modules[p.module.0 as usize].path.as_str(),
                p.provenance.line,
            )
        })
        .collect();
    assert_eq!(cites.get("core"), Some(&Some(6)), "{cites:?}");
    assert_eq!(cites.get("svg"), Some(&Some(7)), "{cites:?}");
    assert_eq!(cites.get("eap/core"), Some(&Some(8)), "{cites:?}");
    assert_eq!(cites.get("eap/svg"), Some(&Some(9)), "{cites:?}");
    // The first argument equals the leaf for `runtime`, not for its eap twin.
    assert_eq!(cites.get("runtime"), Some(&Some(10)), "{cites:?}");
    assert_eq!(cites.get("eap/runtime"), Some(&Some(11)), "{cites:?}");
    // A unique leaf that no literal names whole: its directory's line.
    assert_eq!(cites.get("eap/serialization"), Some(&Some(12)), "{cites:?}");
    assert_eq!(assert_cites_name(&spec, &out, |_, _| false), 15);
}

#[test]
fn gradle_fixture_repos_cite_named_lines() {
    for spec in [groovy_repo(), kotlin_repo(), junit_like_repo()] {
        let out = run(&spec);
        assert!(assert_cites_name(&spec, &out, |_, _| false) > 0);
    }
}

#[test]
fn maven_fixture_repos_cite_named_lines() {
    // POM facts cite the `<artifactId>` line, not `<project>`,
    // `<dependency>` or `<plugin>`.
    let pom_specs: Vec<Vec<(&str, &str)>> = vec![
        maven_repo(),
        vec![("pom.xml", PLUGIN_DEPS_POM)],
        vec![("pom.xml", REPORTING_POM)],
    ];
    for spec in pom_specs {
        let out = run(&spec);
        assert!(assert_cites_name(&spec, &out, |_, _| false) > 0);
    }
}

// ------------------------------------------------- published_form (Maven)

mod published_form {
    use super::*;
    use crate::model::{PublishedForm, PublishedHow, published_why as why};

    fn pom(build: &str, deps: &str, extra: &str) -> String {
        format!(
            r#"<project>
  <groupId>org.ex</groupId><artifactId>agg</artifactId><version>1</version>
  <dependencies>{deps}</dependencies>
  <build><plugins>{build}</plugins></build>
  {extra}
</project>"#
        )
    }

    const DEPS: &str = r#"
    <dependency><groupId>org.ex</groupId><artifactId>impl</artifactId><version>1</version></dependency>
    <dependency><groupId>org.other</groupId><artifactId>kept</artifactId><version>1</version></dependency>
    <dependency><groupId>org.ex</groupId><artifactId>prov</artifactId><version>1</version><scope>provided</scope></dependency>
    <dependency><groupId>junit</groupId><artifactId>junit</artifactId><version>4</version><scope>test</scope></dependency>"#;

    fn shade(cfg: &str, exec_extra: &str) -> String {
        format!(
            r#"<plugin><artifactId>maven-shade-plugin</artifactId>
  <executions><execution>{exec_extra}<goals><goal>shade</goal></goals></execution></executions>
  <configuration>{cfg}</configuration></plugin>"#
        )
    }

    fn verdict(
        out: &ParseOutput,
        coord: &str,
    ) -> (PublishedForm, Option<PublishedHow>, Option<String>) {
        let d = one(out, "pom.xml", coord);
        let p = d.published.as_ref().expect("publishable row has a verdict");
        (p.form, p.how, p.why.clone())
    }

    const INCLUDE_EX: &str =
        "<artifactSet><includes><include>org.ex:*</include></includes></artifactSet>";

    #[test]
    fn shade_with_reduced_pom_bundles_the_artifact_set() {
        let out = run(&[("pom.xml", &pom(&shade(INCLUDE_EX, ""), DEPS, ""))]);
        assert_eq!(
            verdict(&out, "org.ex:impl"),
            (
                PublishedForm::Differs,
                Some(PublishedHow::Bundled),
                Some(why::SHADE_REDUCED_POM.into())
            )
        );
        // Outside the artifact set, and provided: kept.
        assert_eq!(verdict(&out, "org.other:kept").0, PublishedForm::Confirmed);
        assert_eq!(verdict(&out, "org.ex:prov").0, PublishedForm::Confirmed);
        // Test rows never carry a verdict.
        assert!(one(&out, "pom.xml", "junit:junit").published.is_none());
        // The plugin row itself (build-plugin scope) neither.
        assert!(
            one(
                &out,
                "pom.xml",
                "org.apache.maven.plugins:maven-shade-plugin"
            )
            .published
            .is_none()
        );
        // No artifactSet: every compile/runtime dependency.
        let out = run(&[("pom.xml", &pom(&shade("", ""), DEPS, ""))]);
        assert_eq!(verdict(&out, "org.other:kept").0, PublishedForm::Differs);
        // Excluded: kept.
        let ex = "<artifactSet><excludes><exclude>org.ex:impl</exclude></excludes></artifactSet>";
        let out = run(&[("pom.xml", &pom(&shade(ex, ""), DEPS, ""))]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
    }

    #[test]
    fn shade_near_misses_stay_confirmed_or_unchecked() {
        // No reduced POM: the POM keeps every dependency.
        let cfg =
            format!("{INCLUDE_EX}<createDependencyReducedPom>false</createDependencyReducedPom>");
        let out = run(&[("pom.xml", &pom(&shade(&cfg, ""), DEPS, ""))]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
        // Execution disabled.
        let out = run(&[(
            "pom.xml",
            &pom(&shade(INCLUDE_EX, "<phase>none</phase>"), DEPS, ""),
        )]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
        // Declared without an execution: never runs.
        let bare = format!(
            "<plugin><artifactId>maven-shade-plugin</artifactId><configuration>{INCLUDE_EX}</configuration></plugin>"
        );
        let out = run(&[("pom.xml", &pom(&bare, DEPS, ""))]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
        // Only in pluginManagement: configured, not run.
        let managed = format!(
            "<build><pluginManagement><plugins>{}</plugins></pluginManagement></build>",
            shade(INCLUDE_EX, "")
        );
        let p = format!(
            r#"<project><groupId>org.ex</groupId><artifactId>agg</artifactId><version>1</version>
  <dependencies>{DEPS}</dependencies>{managed}</project>"#
        );
        let out = run(&[("pom.xml", &p)]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
        // A computed artifact set.
        let cfg = "<artifactSet><includes><include>${shade.set}</include></includes></artifactSet>";
        let out = run(&[("pom.xml", &pom(&shade(cfg, ""), DEPS, ""))]);
        assert_eq!(
            verdict(&out, "org.ex:impl"),
            (
                PublishedForm::Unchecked,
                None,
                Some(why::COMPUTED_CONFIG.into())
            )
        );
        // An attached shaded artifact.
        let cfg = format!("{INCLUDE_EX}<shadedArtifactAttached>true</shadedArtifactAttached>");
        let out = run(&[("pom.xml", &pom(&shade(&cfg, ""), DEPS, ""))]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Unchecked);
    }

    #[test]
    fn flatten_removing_dependencies_drops_them() {
        let flatten = |cfg: &str| {
            format!(
                r#"<plugin><groupId>org.codehaus.mojo</groupId><artifactId>flatten-maven-plugin</artifactId>
  <configuration>{cfg}</configuration>
  <executions><execution><id>flatten</id><phase>process-resources</phase><goals><goal>flatten</goal></goals></execution></executions></plugin>"#
            )
        };
        let out = run(&[(
            "pom.xml",
            &pom(
                &flatten("<pomElements><dependencies>remove</dependencies></pomElements>"),
                DEPS,
                "",
            ),
        )]);
        assert_eq!(
            verdict(&out, "org.ex:impl"),
            (
                PublishedForm::Differs,
                Some(PublishedHow::Dropped),
                Some(why::FLATTEN_REMOVES_DEPENDENCIES.into())
            )
        );
        assert_eq!(verdict(&out, "org.ex:prov").0, PublishedForm::Differs);
        // Near-miss: any other flatten configuration is not settled.
        let out = run(&[(
            "pom.xml",
            &pom(
                &flatten("<flattenMode>resolveCiFriendliesOnly</flattenMode>"),
                DEPS,
                "",
            ),
        )]);
        assert_eq!(
            verdict(&out, "org.ex:impl"),
            (
                PublishedForm::Unchecked,
                None,
                Some(why::COMPUTED_CONFIG.into())
            )
        );
    }

    #[test]
    fn confirmed_never_with_external_parent_profile_or_extension() {
        // Plain POM: confirmed.
        let out = run(&[("pom.xml", &pom("", DEPS, ""))]);
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
        // A parent outside the corpus.
        let child = r#"<project>
  <parent><groupId>org.up</groupId><artifactId>up-parent</artifactId><version>1</version></parent>
  <artifactId>agg</artifactId>
  <dependencies><dependency><groupId>org.ex</groupId><artifactId>impl</artifactId><version>1</version></dependency></dependencies>
</project>"#;
        let out = run(&[("pom.xml", child)]);
        assert_eq!(
            verdict(&out, "org.ex:impl"),
            (
                PublishedForm::Unchecked,
                None,
                Some(why::EXTERNAL_PARENT.into())
            )
        );
        assert_eq!(
            verdict(&out, "org.up:up-parent").2.as_deref(),
            Some(why::EXTERNAL_PARENT)
        );
        // A profile that mentions shade.
        let prof = format!(
            "<profiles><profile><id>p</id><build><plugins>{}</plugins></build></profile></profiles>",
            shade("", "")
        );
        let out = run(&[("pom.xml", &pom("", DEPS, &prof))]);
        assert_eq!(
            verdict(&out, "org.ex:impl").2.as_deref(),
            Some(why::PROFILE_GATED)
        );
        // A row declared inside a profile.
        let prof = r#"<profiles><profile><id>p</id><dependencies><dependency><groupId>org.p</groupId><artifactId>only-in-profile</artifactId><version>1</version></dependency></dependencies></profile></profiles>"#;
        let out = run(&[("pom.xml", &pom("", DEPS, prof))]);
        assert_eq!(
            verdict(&out, "org.p:only-in-profile").2.as_deref(),
            Some(why::PROFILE_GATED)
        );
        assert_eq!(verdict(&out, "org.ex:impl").0, PublishedForm::Confirmed);
        // A build extension.
        let ext = r#"<plugin><groupId>org.x</groupId><artifactId>ext-plugin</artifactId><extensions>true</extensions></plugin>"#;
        let out = run(&[("pom.xml", &pom(ext, DEPS, ""))]);
        assert_eq!(
            verdict(&out, "org.ex:impl").2.as_deref(),
            Some(why::UNMODELLED_BUILD_EXTENSION)
        );
        // A module that does not deploy.
        let skip = "<properties><maven.deploy.skip>true</maven.deploy.skip></properties>";
        let out = run(&[("pom.xml", &pom("", DEPS, skip))]);
        assert_eq!(
            verdict(&out, "org.ex:impl").2.as_deref(),
            Some(why::NOT_PUBLISHED)
        );
    }

    #[test]
    fn a_corpus_parent_with_shade_is_inherited_and_is_the_basis() {
        let parent = format!(
            r#"<project><groupId>org.ex</groupId><artifactId>ex-parent</artifactId><version>1</version><packaging>pom</packaging>
  <build><plugins>{}</plugins></build></project>"#,
            shade(INCLUDE_EX, "")
        );
        let child = r#"<project>
  <parent><groupId>org.ex</groupId><artifactId>ex-parent</artifactId><version>1</version></parent>
  <artifactId>agg</artifactId>
  <dependencies><dependency><groupId>org.ex</groupId><artifactId>impl</artifactId><version>1</version></dependency></dependencies>
</project>"#;
        let mut index = PomIndex::new();
        index.add_snapshot(
            &snap("example.com/parent"),
            &files(&[("pom.xml", &parent)]),
            &Limits::DEFAULT,
        );
        let corpus = JvmCorpusParser::new(Arc::new(index));
        let out = run_with(&corpus, "example.com/user", &[("pom.xml", child)]);
        let d = one(&out, "pom.xml", "org.ex:impl");
        let p = d.published.as_ref().unwrap();
        assert_eq!(p.form, PublishedForm::Differs);
        assert_eq!(p.basis.len(), 1);
        assert_eq!(p.basis[0].repo_id, "example.com/parent");
        assert_eq!(p.basis[0].ref_name, "refs/heads/main");
        assert_eq!(p.basis[0].path, "pom.xml");
    }

    #[test]
    fn shade_patterns() {
        use super::super::maven::shade_pattern_matches as m;
        assert_eq!(m("org.ex:*", "org.ex", "a"), Some(true));
        assert_eq!(m("org.ex", "org.ex", "a"), Some(true));
        assert_eq!(m("org.*", "org.ex", "a"), Some(true));
        assert_eq!(m("*:impl", "org.ex", "impl"), Some(true));
        assert_eq!(m("org.ex:impl", "org.ex", "impl2"), Some(false));
        assert_eq!(m("org.ex:impl:jar:*", "org.ex", "impl"), None);
        assert_eq!(m("org.ex:impl:*:*", "org.ex", "impl"), Some(true));
    }
}

// ------------------------------------------ Gradle published form (§5.1)

fn verdict(d: &Dependency) -> (String, Option<String>, Option<String>) {
    let p = d.published.as_ref().expect("publishable row has a verdict");
    (
        p.form.as_str().to_string(),
        p.how.map(|h| h.as_str().to_string()),
        p.why.clone(),
    )
}

const GLIB: &str = r#"plugins {
    `java-library`
    `maven-publish`
}
group = "org.ex"
version = "1.0"
dependencies {
    api("org.dep:api-dep:1.0")
    implementation("org.dep:impl-dep:1.0")
    runtimeOnly("org.dep:rt-dep:1.0")
    compileOnly("org.dep:co-dep:1.0")
    compileOnlyApi("org.dep:coa-dep:1.0")
    api(platform("org.dep:bom:1.0"))
    testImplementation("org.dep:test-dep:1.0")
    fooImplementation("org.dep:feature-dep:1.0")
    if (System.getenv("X") != null) {
        api("org.dep:cond-dep:1.0")
    }
}
publishing {
    publications {
        create<MavenPublication>("maven") {
            from(components["java"])
        }
    }
}
"#;

#[test]
fn gradle_published_form_rule_table() {
    let out = run(&[
        ("settings.gradle.kts", "rootProject.name = \"lib\"\n"),
        ("build.gradle.kts", GLIB),
    ]);
    let v = |c: &str| verdict(one(&out, "build.gradle.kts", c));
    let s = |x: &str| Some(x.to_string());
    assert_eq!(v("org.dep:api-dep"), ("confirmed".into(), None, None));
    assert_eq!(
        v("org.dep:impl-dep"),
        (
            "differs".into(),
            s("rescoped"),
            s("gradle_implementation_runtime")
        )
    );
    assert_eq!(v("org.dep:rt-dep"), ("confirmed".into(), None, None));
    assert_eq!(
        v("org.dep:co-dep"),
        ("differs".into(), s("dropped"), s("gradle_compile_only"))
    );
    assert_eq!(
        v("org.dep:coa-dep"),
        ("unchecked".into(), None, s("consumer_tool_dependent"))
    );
    // Platform rows and source-set-prefixed configurations: no rule.
    assert_eq!(v("org.dep:bom").2, s("not_computed"));
    assert_eq!(v("org.dep:feature-dep").2, s("not_computed"));
    // A declaration inside a branch is not known to be published.
    assert_eq!(
        v("org.dep:cond-dep"),
        ("unchecked".into(), None, s("computed_config"))
    );
    assert!(
        one(&out, "build.gradle.kts", "org.dep:test-dep")
            .published
            .is_none()
    );
}

#[test]
fn gradle_published_form_groovy_and_java_plugin() {
    let groovy = "apply plugin: 'java'\napply plugin: 'maven-publish'\ngroup = 'org.ex'\ndependencies {\n    implementation 'org.dep:impl-dep:1.0'\n    api 'org.dep:api-dep:1.0'\n}\npublishing {\n    publications {\n        maven(MavenPublication) {\n            from components.java\n        }\n    }\n}\n";
    let out = run(&[("build.gradle", groovy)]);
    let v = |c: &str| verdict(one(&out, "build.gradle", c));
    assert_eq!(v("org.dep:impl-dep").1.as_deref(), Some("rescoped"));
    // `api` does not exist without java-library: never confirmed.
    assert_eq!(v("org.dep:api-dep").2.as_deref(), Some("computed_config"));
}

#[test]
fn gradle_published_form_near_misses_stay_unchecked() {
    let why = |files: &[(&str, &str)], manifest: &str| {
        let out = run(files);
        verdict(one(&out, manifest, "org.dep:api-dep")).2
    };
    let lib = GLIB.to_string();
    // Convention plugin applied by id.
    let conv = lib.replace(
        "`maven-publish`",
        "`maven-publish`\n    id(\"my.java-conventions\")",
    );
    assert_eq!(
        why(
            &[
                ("build.gradle.kts", &conv),
                (
                    "buildSrc/src/main/kotlin/my.java-conventions.gradle.kts",
                    "plugins { `java-library` }\n"
                ),
            ],
            "build.gradle.kts"
        )
        .as_deref(),
        Some("convention_plugin")
    );
    // Root cross-project block that applies plugins.
    let sub = lib.clone();
    assert_eq!(
        why(
            &[
                ("settings.gradle.kts", "include(\":a\")\n"),
                (
                    "build.gradle.kts",
                    "subprojects {\n    apply(plugin = \"java-library\")\n}\n"
                ),
                ("a/build.gradle.kts", &sub),
            ],
            "a/build.gradle.kts"
        )
        .as_deref(),
        Some("convention_plugin")
    );
    // A root block that only sets repositories and coordinates is harmless.
    assert_eq!(
        why(
            &[
                ("settings.gradle.kts", "include(\":a\")\n"),
                (
                    "build.gradle.kts",
                    "allprojects {\n    group = \"org.ex\"\n    repositories { mavenCentral() }\n}\n"
                ),
                ("a/build.gradle.kts", &sub),
            ],
            "a/build.gradle.kts"
        ),
        None
    );
    // Unknown third-party plugin, POM rewriting, shadow component, feature variant.
    let unknown = lib.replace(
        "`maven-publish`",
        "`maven-publish`\n    id(\"org.example.custom\") version \"1\"",
    );
    assert_eq!(
        why(&[("build.gradle.kts", &unknown)], "build.gradle.kts").as_deref(),
        Some("computed_config")
    );
    let xml = lib.replace(
        "from(components[\"java\"])",
        "from(components[\"java\"])\n            pom { withXml { } }",
    );
    assert_eq!(
        why(&[("build.gradle.kts", &xml)], "build.gradle.kts").as_deref(),
        Some("computed_config")
    );
    let shadow = lib.replace("from(components[\"java\"])", "from(components[\"shadow\"])");
    assert_eq!(
        why(&[("build.gradle.kts", &shadow)], "build.gradle.kts").as_deref(),
        Some("gradle_shadow_component")
    );
    let feature = lib.replace("group = \"org.ex\"", "group = \"org.ex\"\njava { registerFeature(\"x\") { usingSourceSet(sourceSets[\"main\"]) } }");
    assert_eq!(
        why(&[("build.gradle.kts", &feature)], "build.gradle.kts").as_deref(),
        Some("unmodelled_variant")
    );
    // A catalog plugin alias the catalog does not name: an unknown plugin.
    let alias = lib.replace(
        "`maven-publish`",
        "`maven-publish`\n    alias(libs.plugins.missing)",
    );
    assert_eq!(
        why(&[("build.gradle.kts", &alias)], "build.gradle.kts").as_deref(),
        Some("computed_config")
    );
    // No publication from the java component.
    let nopub = lib.replace("from(components[\"java\"])", "");
    assert_eq!(
        why(&[("build.gradle.kts", &nopub)], "build.gradle.kts").as_deref(),
        Some("computed_config")
    );
    // No publishing plugin at all: no rule, as before.
    let none = lib.replace("    `maven-publish`\n", "");
    assert_eq!(
        why(&[("build.gradle.kts", &none)], "build.gradle.kts").as_deref(),
        Some("not_computed")
    );
}

/// Whether `script` of a project is noted as not read in full.
fn noted(path: &str, script: &str, more: &[(&str, &str)]) -> bool {
    let mut files = vec![(path, script)];
    files.extend(more);
    let files: Vec<SourceFile> = files
        .iter()
        .map(|(p, t)| SourceFile {
            path: (*p).into(),
            blob_oid: "a".repeat(40),
            kind: crate::parser::FileKind::Manifest,
            bytes: t.as_bytes().to_vec(),
        })
        .collect();
    let snapshot = crate::model::SnapshotId {
        repo_id: "h/r".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c".repeat(40),
    };
    let out = JvmParser.parse(&ParseInput {
        snapshot: &snapshot,
        files: &files,
        unread: &[],
        gitlinks: &[],
        symlinks: &[],
        superproject_url: "",
        limits: &Limits::DEFAULT,
    });
    out.diagnostics.iter().any(|d| {
        d.provenance.path == path && d.message.starts_with(crate::model::not_in_full::PREFIX)
    })
}

/// In a `dependencies` block, what is no declaration and may add one is
/// noted; every ordinary form is read.
#[test]
fn a_statement_that_is_no_declaration_is_noted() {
    let block = |s: &str| format!("dependencies {{\n    {s}\n}}\n");
    for s in [
        "common()",
        "if (x) implementation('g:a:1')",
        "libraries.common(this)",
        "\"$configuration\" 'g:a:1'",
        "handler.implementation 'g:a:1'",
    ] {
        assert!(noted("build.gradle", &block(s), &[]), "{s}");
    }
    for s in [
        "implementation 'g:a:1'",
        "implementation('g:a:1') { exclude group: 'x' }",
        "implementation 'g:a:1', 'g:b:1'",
        "implementation(libs.a).because('x')",
        "\"implementation\"('g:a:1')",
        "implementation project(':a')",
        "if (x) {\n        implementation('g:a:1')\n    } else {\n        api 'g:b:1'\n    }",
        "['g:a:1'].each { implementation it }",
        "constraints {\n        api 'g:a:1'\n    }",
        "components.all(Rule)",
        "add('api', 'g:a:1')",
    ] {
        assert!(!noted("build.gradle", &block(s), &[]), "{s}");
    }
}

/// Build logic that may add a dependency counts for the scripts that can use
/// it, and only for those.
#[test]
fn build_logic_counts_where_it_is_used() {
    let adds = (
        "buildSrc/src/main/kotlin/Extra.kt",
        "class Extra : Plugin<Project> {\n    override fun apply(p: Project) { p.dependencies.add(\"api\", \"g:a:1\") }\n}\n",
    );
    let plain = (
        "buildSrc/src/main/kotlin/V.kt",
        "object V { const val a = \"1\" }\n",
    );
    for (script, logic, want) in [
        ("plugins { id 'java' }\n", adds, false),
        ("plugins { id 'java' }\napply plugin: Extra\n", adds, true),
        ("plugins { id 'my-plugin' }\n", adds, true),
        ("plugins { id 'org.ex.x' version '1' }\n", adds, false),
        ("plugins { id 'org.ex.x' }\n", adds, true),
        ("plugins { id 'org.ex.x' }\n", plain, false),
    ] {
        assert_eq!(noted("build.gradle", script, &[logic]), want, "{script}");
    }
}

/// The files of a build, as the parser gets them.
pub(super) fn parse_all(
    files: &[(String, String)],
    symlinks: &[String],
) -> crate::parser::ParseOutput {
    let files: Vec<SourceFile> = files
        .iter()
        .map(|(p, t)| SourceFile {
            path: p.clone(),
            blob_oid: "a".repeat(40),
            kind: crate::parser::FileKind::Manifest,
            bytes: t.as_bytes().to_vec(),
        })
        .collect();
    let snapshot = crate::model::SnapshotId {
        repo_id: "h/r".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c".repeat(40),
    };
    JvmParser.parse(&ParseInput {
        snapshot: &snapshot,
        files: &files,
        unread: &[],
        gitlinks: &[],
        symlinks,
        superproject_url: "",
        limits: &Limits::DEFAULT,
    })
}

/// A project of the build whose folder, or one above it, is a submodule has
/// declarations that no row shows. One below it is no project of its own.
#[test]
fn a_gradle_project_in_a_submodule_is_noted() {
    let run = |settings: &str, submodule: &str, link: &str| {
        let file = |path: &str, text: &str| SourceFile {
            path: path.into(),
            blob_oid: "a".repeat(40),
            kind: crate::parser::FileKind::Manifest,
            bytes: text.as_bytes().to_vec(),
        };
        let out = JvmParser.parse(&ParseInput {
            snapshot: &crate::model::SnapshotId {
                repo_id: "h/r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".repeat(40),
            },
            files: &[
                file("w/settings.gradle", settings),
                file("w/app/build.gradle", "plugins { id 'java' }\n"),
            ],
            unread: &[],
            gitlinks: &[crate::parser::Gitlink {
                path: submodule.into(),
                is_text: true,
                commit: "c".repeat(40),
            }],
            symlinks: &[link.to_string()],
            superproject_url: "",
            limits: &Limits::DEFAULT,
        });
        let open = |d: &&crate::model::Diagnostic| {
            d.message.starts_with(crate::model::not_in_full::PREFIX)
        };
        let of = out.diagnostics.iter().filter(open);
        of.map(|d| (d.provenance.line, d.message.clone()))
            .collect::<Vec<_>>()
    };
    let gone = (Some(2), crate::model::not_in_full::MEMBER.to_string());
    let link = (Some(2), crate::model::not_in_full::LINK.to_string());
    let app = "include ':app'\n";
    let lib = format!("{app}include ':libs:one'\n");
    let moved = format!("{app}include ':x'\nproject(':x').projectDir = file('../ext/x')\n");
    let flat = format!("{app}includeFlat 'y', 'x'\n");
    let flat_moved = format!("{app}includeFlat('x')\nproject(':x').projectDir = file('z')\n");
    for (settings, submodule, want) in [
        (&lib, "w/other", vec![]),
        (&lib, "libs/one", vec![]),
        (&lib, "w/libs/one", vec![gone.clone()]),
        (&lib, "w/libs", vec![gone.clone()]),
        (&lib, "w/libs/one/src", vec![]),
        (&moved, "ext/x", vec![gone.clone()]),
        (&moved, "ext", vec![gone.clone()]),
        (&moved, "w/x", vec![]),
        (&flat, "x", vec![gone.clone()]),
        (&flat, "w/x", vec![]),
        (&flat, "x/y", vec![]),
        (&flat_moved, "w/z", vec![gone.clone()]),
        (&flat_moved, "x", vec![]),
    ] {
        assert_eq!(run(settings, submodule, "none"), want, "{submodule}");
    }
    assert_eq!(run(&lib, "none", "w/libs"), [link]);
}

/// A plugin that nothing here makes can be in a source folder that is a link
/// or a submodule: of the `buildSrc` of the same build, wherever that build
/// is, or of a build it includes. Gradle finds it there, and nowhere else.
#[test]
fn a_source_folder_of_the_build_logic_that_is_away_is_noted() {
    let run = |away: &str, is_link: bool| {
        let file = |path: &str, text: &str| SourceFile {
            path: path.into(),
            blob_oid: "a".repeat(40),
            kind: crate::parser::FileKind::Manifest,
            bytes: text.as_bytes().to_vec(),
        };
        let link = crate::parser::Gitlink {
            path: away.into(),
            is_text: true,
            commit: "c".repeat(40),
        };
        let uses = "plugins { id 'org.ex.own' }\n";
        let makes = "plugins { id 'groovy-gradle-plugin' }\n";
        let out = JvmParser.parse(&ParseInput {
            snapshot: &crate::model::SnapshotId {
                repo_id: "h/r".into(),
                ref_name: "refs/heads/main".into(),
                commit: "c".repeat(40),
            },
            files: &[
                file("settings.gradle", "include 'w'\n"),
                file("build.gradle", uses),
                file("w/settings.gradle", "includeBuild '../build-logic'\n"),
                file("w/a/build.gradle", uses),
                file("build-logic/settings.gradle", ""),
                file("build-logic/build.gradle", makes),
                file("build-logic/src/main/java/A.java", "class A {}\n"),
            ],
            unread: &[],
            gitlinks: if is_link {
                &[]
            } else {
                std::slice::from_ref(&link)
            },
            symlinks: if is_link {
                std::slice::from_ref(&link.path)
            } else {
                &[]
            },
            superproject_url: "",
            limits: &Limits::DEFAULT,
        });
        let open = out
            .diagnostics
            .iter()
            .filter(|d| d.message.starts_with(crate::model::not_in_full::PREFIX));
        open.map(|d| d.provenance.path.clone()).collect::<Vec<_>>()
    };
    let (root, nested) = ("build.gradle", "w/a/build.gradle");
    for (away, want) in [
        ("buildSrc", Some(root)),
        ("buildSrc/src", Some(root)),
        ("buildSrc/src/main", Some(root)),
        ("buildSrc/src/main/groovy", Some(root)),
        ("buildSrc/src/main/kotlin/org/ex", Some(root)),
        ("buildSrc/x/src/main/java", Some(root)),
        ("w/buildSrc", Some(nested)),
        ("w/buildSrc/src", Some(nested)),
        ("w/buildSrc/src/main/kotlin", Some(nested)),
        ("build-logic/src/main/kotlin", Some(nested)),
        ("build-logic/x/src", Some(nested)),
        // For the scripts of the included build only.
        ("build-logic/buildSrc", None),
        ("build-logic/buildSrc/src", None),
        ("buildSrc/buildSrc/src", None),
        // No sources of the plugins, or of no build logic.
        ("buildSrc/src/test", None),
        ("buildSrc/src/mainly", None),
        ("buildSrc/docs", None),
        ("buildSrc2/src", None),
        ("src", None),
        ("w/a/src/main/java", None),
    ] {
        for is_link in [false, true] {
            let want: Vec<&str> = want.into_iter().collect();
            assert_eq!(run(away, is_link), want, "{away} {is_link}");
        }
    }
}

/// The paths of the files that are noted as not read in full.
pub(super) fn notes_of(files: &[(String, String)]) -> Vec<String> {
    let out = parse_all(files, &[]);
    let open =
        |d: &&crate::model::Diagnostic| d.message.starts_with(crate::model::not_in_full::PREFIX);
    let of = out.diagnostics.iter().filter(open);
    of.map(|d| d.provenance.path.clone()).collect()
}

/// The notes on files not read in full, as `path#line message`.
fn open_notes(files: &[(&str, &str)]) -> Vec<String> {
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
        .collect();
    let prefix = crate::model::not_in_full::PREFIX;
    parse_all(&files, &[])
        .diagnostics
        .iter()
        .filter_map(|d| {
            let m = d.message.strip_prefix(prefix)?;
            let line = d.provenance.line.map_or(String::new(), |l| format!("#{l}"));
            Some(format!("{}{line} {m}", d.provenance.path))
        })
        .collect()
}

/// Twice the files of each kind, each with twice as much in it where one
/// file can hold all: about twice the work of linking them.
#[test]
fn the_work_of_linking_a_build_grows_with_it() {
    type Make = fn(usize) -> (Vec<(String, String)>, Vec<String>);
    fn own<const N: usize>(f: [(&str, String); N]) -> Vec<(String, String)> {
        f.into_iter().map(|(p, t)| (p.to_string(), t)).collect()
    }
    let shapes: [(&str, Make); 14] = [
        ("a chain of applied scripts", |n| {
            let link = |i: usize| {
                (
                    format!("g/s{i}.gradle"),
                    format!("apply from: 's{}.gradle'\n", i + 1),
                )
            };
            let mut f: Vec<_> = (0..n).map(link).collect();
            f.push((format!("g/s{n}.gradle"), "x = 1\n".into()));
            f.extend((0..n).map(|i| {
                (
                    format!("p{i}/build.gradle"),
                    "apply from: '../g/s0.gradle'\n".into(),
                )
            }));
            (f, vec![])
        }),
        ("scripts that apply every script", |n| {
            let k = n / 40;
            let every: String = (0..k)
                .map(|i| format!("apply from: 's{i}.gradle'\n"))
                .collect();
            let f = (0..40).map(|i| (format!("g/a{i}.gradle"), every.clone()));
            let mut f: Vec<_> = f.collect();
            f.extend((0..k).map(|i| (format!("g/s{i}.gradle"), String::new())));
            (f, vec![])
        }),
        ("classes that use each other", |n| {
            let f = (0..n).map(|i| {
                (
                    format!("buildSrc/src/main/kotlin/C{i}.kt"),
                    format!("class C{i} {{ val x = C{}() }}\n", (i + 1) % n),
                )
            });
            let mut f: Vec<_> = f.collect();
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), format!("C{i}.go()\n"))));
            (f, vec![])
        }),
        ("builds that include builds", |n| {
            let mut f = Vec::new();
            for i in 0..n {
                f.push((
                    format!("b{i}/settings.gradle"),
                    format!("includeBuild('../b{}')\n", (i + 1) % n),
                ));
                f.push((
                    format!("b{i}/build.gradle"),
                    "plugins { id 'java-gradle-plugin' }\n".into(),
                ));
                f.push((
                    format!("b{i}/build-logic/src/main/java/P{i}.java"),
                    format!("class P{i} {{ void x() {{ p.getDependencies().add(y); }} }}\n"),
                ));
            }
            (f, vec![])
        }),
        ("one settings script with every project", |n| {
            let s: String = (0..n)
                .map(|i| format!("include ':a{i}'\nproject(':a{i}').projectDir = file('d{i}')\n"))
                .collect();
            (own([("settings.gradle", s)]), vec!["elsewhere".into()])
        }),
        ("one catalog and one block with every plugin", |n| {
            let cat: String = (0..n)
                .map(|i| format!("a{i} = {{ id = \"x.a{i}\" }}\n"))
                .collect();
            let uses: String = (0..n)
                .map(|i| format!("  alias(libs.plugins.a{i})\n"))
                .collect();
            (
                own([
                    ("gradle/libs.versions.toml", format!("[plugins]\n{cat}")),
                    ("build.gradle", format!("plugins {{\n{uses}}}\n")),
                ]),
                vec![],
            )
        }),
        ("every project gets every plugin from the root", |n| {
            let uses: String = (0..n)
                .map(|i| format!("  apply plugin: 'x.a{i}'\n"))
                .collect();
            let mut f = own([("build.gradle", format!("subprojects {{\n{uses}}}\n"))]);
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), String::new())));
            (f, vec![])
        }),
        ("every project gets every script from the root", |n| {
            let uses: String = (0..n)
                .map(|i| format!("  apply plugin: 'c{i}'\n"))
                .collect();
            let mut f = own([("build.gradle", format!("subprojects {{\n{uses}}}\n"))]);
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), String::new())));
            f.extend((0..n).map(|i| {
                (
                    format!("buildSrc/src/main/groovy/c{i}.gradle"),
                    String::new(),
                )
            }));
            (f, vec![])
        }),
        ("scripts of plugins that apply each other", |n| {
            let every: String = (0..n / 8)
                .map(|i| format!("apply plugin: 'c{i}'\n"))
                .collect();
            let mut f: Vec<_> = (0..8)
                .map(|i| {
                    (
                        format!("buildSrc/src/main/groovy/c{i}.gradle"),
                        every.clone(),
                    )
                })
                .collect();
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), "apply plugin: 'c0'\n".into())));
            (f, vec![])
        }),
        ("blocks for every project in the root script", |n| {
            let all: String = (0..n)
                .map(|i| format!("project(':p{i}') {{ dependencies {{ api 'g:a:1' }} }}\n"))
                .collect();
            let mut f = own([("build.gradle", all)]);
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), String::new())));
            (f, vec![])
        }),
        ("blocks for those below in every script", |n| {
            let own = "subprojects { dependencies { api 'g:a:1' } }\nsubprojects.each { p -> p.dependencies { api 'g:b:1' } }\nproject(':p0') { dependencies { api 'g:c:1' } }\n";
            let all: String = (0..n).map(|i| format!("include 'p{i}'\n")).collect();
            let mut f = vec![("settings.gradle".to_string(), all)];
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), own.to_string())));
            (f, vec![])
        }),
        ("a convention script with blocks for others", |n| {
            let every: String = (0..8)
                .map(|i| format!("configure(rootProject.subprojects.findAll {{ it.name != 'x{i}' }}) {{ project(':p{i}') {{ dependencies {{ api 'g:a{i}:1' }} }} }}\nsubprojects {{ dependencies {{ api 'g:b{i}:1' }} }}\n"))
                .collect();
            let mut f = vec![("buildSrc/src/main/groovy/c.gradle".to_string(), every)];
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), "apply plugin: 'c'\n".into())));
            (f, vec![])
        }),
        ("plugins without a name", |n| {
            let all: String = (0..n)
                .map(|i| format!("x{i} {{ id = \"$g.x{i}\"; implementationClass = 'C{i}' }}\n"))
                .collect();
            let mut f = own([("buildSrc/build.gradle", all)]);
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle"), "plugins { id 'x' }\n".into())));
            (f, vec![])
        }),
        ("filters over every project", |n| {
            let set: String = (0..n).map(|i| format!("\"p{i}\", ")).collect();
            let mut f = own([(
                "buildSrc/src/main/kotlin/S.kt",
                format!("val skip = setOf({set}\"z\")\n"),
            )]);
            let one = "configure(subprojects.filter { !skip.contains(it.name) }) {\n  apply(plugin = \"c\")\n}\n";
            f.extend(own([
                ("build.gradle.kts", one.repeat(n)),
                (
                    "buildSrc/src/main/kotlin/c.gradle.kts",
                    "dependencies { api(\"g:a:1\") }\n".into(),
                ),
            ]));
            f.extend((0..n).map(|i| (format!("p{i}/build.gradle.kts"), String::new())));
            (f, vec![])
        }),
    ];
    for (what, make) in shapes {
        let steps = |n: usize| {
            let (files, links) = make(n);
            crate::work::steps_of(|| {
                parse_all(&files, &links);
            })
        };
        let (one, two) = (steps(400), steps(800));
        println!("{what}: {one} {two}");
        assert!(one > 400 && two < one * 5 / 2, "{what}: {one} {two}");
    }
}

/// A chain of scripts is followed to its end, however long it is, and a
/// circle ends.
#[test]
fn a_chain_of_applied_scripts_is_followed_to_its_end() {
    let chain = |n: usize, last: &str| {
        let mut f = vec![(
            "build.gradle".to_string(),
            "apply from: 's0.gradle'\n".to_string(),
        )];
        for i in 0..n {
            f.push((
                format!("s{i}.gradle"),
                format!("apply from: 's{}.gradle'\n", i + 1),
            ));
        }
        f.push((format!("s{n}.gradle"), last.to_string()));
        let f: Vec<(&str, &str)> = f.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        open_notes(&f)
    };
    let declares = "dependencies { api 'g:a:1' }\n";
    let applied = "build.gradle#1 it applies a script that declares dependencies or was not read";
    for n in [0, 1, 20, 2000] {
        assert_eq!(chain(n, declares), [applied], "{n}");
        assert!(chain(n, "x = 1\n").is_empty(), "{n}");
        assert!(chain(n, "apply from: 's0.gradle'\n").is_empty(), "{n}");
        assert_eq!(chain(n, "apply from: 'gone.gradle'\n"), [applied], "{n}");
    }
}

/// A path is looked for beside the script and then at the root of the build.
#[test]
fn an_applied_script_is_found_beside_the_script_or_at_the_root() {
    const EMPTY: &str = "x = 1\n";
    const DECLARES: &str = "dependencies { api 'g:a:1' }\n";
    let run = |from: &str, near: Option<&str>, root: Option<&str>| {
        let script = format!("apply from: {from}\n");
        let mut f = vec![
            ("b/settings.gradle", ""),
            ("b/svc/build.gradle", script.as_str()),
        ];
        f.extend(near.map(|t| ("b/svc/g/m.gradle", t)));
        f.extend(root.map(|t| ("b/g/m.gradle", t)));
        !open_notes(&f).is_empty()
    };
    let near = "'g/m.gradle'";
    let root = "\"$rootDir/g/m.gradle\"";
    for (from, a, b, want) in [
        (near, Some(EMPTY), Some(DECLARES), false),
        (near, Some(DECLARES), Some(EMPTY), true),
        (near, None, Some(EMPTY), false),
        (near, None, Some(DECLARES), true),
        (near, None, None, true),
        (root, Some(DECLARES), Some(EMPTY), false),
        (root, Some(EMPTY), Some(DECLARES), true),
        (root, Some(EMPTY), None, true),
    ] {
        assert_eq!(run(from, a, b), want, "{from} {a:?} {b:?}");
    }
}

/// A convention script that adds a dependency by code counts for whoever
/// applies it, also through another one, and not for the others.
#[test]
fn a_convention_script_that_adds_counts_for_its_users() {
    let conv = |id: &str| format!("buildSrc/src/main/kotlin/{id}.gradle.kts");
    let (adds, uses, plain) = (conv("adds"), conv("uses"), conv("plain"));
    let run = |script: &str| {
        open_notes(&[
            ("build.gradle.kts", script),
            (&adds, "dependencies.add(\"api\", \"g:a:1\")\n"),
            (&uses, "plugins { id(\"adds\") }\n"),
            (&plain, "dependencies { api(\"g:a:1\") }\n"),
        ])
    };
    let note = |l: u32| format!("build.gradle.kts#{l} code of the build may add dependencies");
    assert_eq!(run("plugins { id(\"adds\") }\n"), [note(1)]);
    assert_eq!(run("\nplugins { id(\"uses\") }\n"), [note(2)]);
    assert!(run("plugins { id(\"plain\") }\n").is_empty());
    assert!(run("plugins { id(\"adds\") apply false }\n").is_empty());
    assert!(run("plugins { adds apply false }\n").is_empty());
    assert_eq!(run("plugins { adds }\n"), [note(1)]);
}

/// Which projects a plugin is for that is applied to more than one.
#[test]
fn a_plugin_for_other_projects_counts_for_these() {
    let class = "class Adds { void apply(p) { p.dependencies.add('api', 'g:a:1') } }\n";
    let run = |at: &str, script: &str| -> Vec<String> {
        let mut f = vec![
            ("settings.gradle", ""),
            (
                "buildSrc/src/main/groovy/my.rows.gradle",
                "dependencies { api 'g:a:1' }\n",
            ),
            ("buildSrc/src/main/groovy/Adds.groovy", class),
        ];
        let all = [
            "build.gradle",
            "a/build.gradle",
            "a/b/build.gradle",
            "c/build.gradle",
        ];
        f.extend(all.iter().map(|p| (*p, if *p == at { script } else { "" })));
        let mut noted: Vec<String> = open_notes(&f)
            .iter()
            .filter_map(|n| {
                Some(
                    n.split(['#', ' '])
                        .next()?
                        .trim_end_matches("build.gradle")
                        .to_string(),
                )
            })
            .collect();
        noted.sort();
        noted
    };
    let top = "build.gradle";
    let a = "a/build.gradle";
    for (at, script, want) in [
        (top, "apply plugin: 'my.adds'", vec![""]),
        (
            top,
            "allprojects { apply plugin: 'my.adds' }",
            vec!["", "a/", "a/b/", "c/"],
        ),
        (
            top,
            "subprojects { apply plugin: 'my.adds' }",
            vec!["", "a/", "a/b/", "c/"],
        ),
        (
            top,
            "subprojects.each { it.apply plugin: 'my.adds' }",
            vec!["", "a/", "a/b/", "c/"],
        ),
        (
            top,
            "project(':a:b') { apply plugin: 'my.adds' }",
            vec!["", "a/b/"],
        ),
        (
            top,
            "project(':a').pluginManager.apply('my.adds')",
            vec!["", "a/"],
        ),
        (
            top,
            "configure(some) { apply plugin: 'my.adds' }",
            vec!["", "a/", "a/b/", "c/"],
        ),
        (
            top,
            "configure(subprojects.filter { it.name != 'c' }) { apply plugin: 'my.adds' }",
            vec!["", "a/", "a/b/"],
        ),
        (
            a,
            "subprojects { apply plugin: 'my.adds' }",
            vec!["a/", "a/b/"],
        ),
        (
            a,
            "project(':c') { apply plugin: 'my.adds' }",
            vec!["a/", "c/"],
        ),
        (a, "rootProject.apply plugin: 'my.adds'", vec!["", "a/"]),
        // The rows of a convention script are read for its own project and
        // for those that the root script names together.
        (a, "apply plugin: 'my.rows'", vec![]),
        (top, "subprojects { apply plugin: 'my.rows' }", vec![]),
        (
            a,
            "subprojects { apply plugin: 'my.rows' }",
            vec!["a/", "a/b/"],
        ),
        (
            top,
            "project(':c') { apply plugin: 'my.rows' }",
            vec!["", "c/"],
        ),
        (
            top,
            "plugins.withId('java') { apply plugin: 'my.adds' }",
            vec![""],
        ),
        (top, "apply plugin: 'java'", vec![]),
    ] {
        assert_eq!(run(at, script), want, "{at}: {script}");
    }
}

/// More convention scripts than one project is read with are disclosed.
#[test]
fn convention_scripts_over_the_cap_are_disclosed() {
    let run = |n: usize| {
        let mut f: Vec<(String, String)> = (0..n)
            .map(|i| {
                (
                    format!("buildSrc/src/main/kotlin/c{i}.gradle.kts"),
                    String::new(),
                )
            })
            .collect();
        let uses: String = (0..n).map(|i| format!("  id 'c{i}'\n")).collect();
        f.push(("build.gradle".into(), format!("plugins {{\n{uses}}}\n")));
        let f: Vec<(&str, &str)> = f.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        open_notes(&f).len()
    };
    let max = super::gradle::MAX_CONVENTIONS;
    assert_eq!((run(max), run(max + 1)), (0, 1));

    // The same from the root script, for each of its projects.
    let run = |n: usize| {
        let mut f: Vec<(String, String)> = (0..n)
            .map(|i| {
                (
                    format!("buildSrc/src/main/kotlin/c{i}.gradle.kts"),
                    String::new(),
                )
            })
            .collect();
        let uses: String = (0..n)
            .map(|i| format!("  apply plugin: 'c{i}'\n"))
            .collect();
        f.push(("build.gradle".into(), format!("subprojects {{\n{uses}}}\n")));
        f.push(("a/build.gradle".into(), String::new()));
        let f: Vec<(&str, &str)> = f.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        open_notes(&f)
    };
    assert!(run(max).is_empty());
    assert_eq!(
        run(max + 9),
        ["a/build.gradle code of the build may add dependencies"]
    );

    // Few scripts, and many uses of each other.
    let run = |k: usize| {
        let every: String = (0..k).map(|i| format!("apply plugin: 'c{i}'\n")).collect();
        let mut f: Vec<(String, String)> = (0..k)
            .map(|i| {
                (
                    format!("buildSrc/src/main/groovy/c{i}.gradle"),
                    every.clone(),
                )
            })
            .collect();
        f.push(("build.gradle".into(), "apply plugin: 'c0'\n".into()));
        let f: Vec<(&str, &str)> = f.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        open_notes(&f).len()
    };
    let side = (1..).find(|k| k * k > super::gradle::MAX_FOLLOWED).unwrap();
    assert_eq!((run(side - 1), run(side)), (0, 1));
}

/// A plugin of an included build whose sources are not read, because its
/// folder has another name than usual: nothing says that it adds nothing.
#[test]
fn a_plugin_without_a_source_that_was_read_is_noted() {
    const REGISTERED: &str = "plugins { id 'java-gradle-plugin' }\ngradlePlugin { plugins { x { id = 'my.x'; implementationClass = 'org.ex.X' } } }\n";
    const ONLY: &str = "plugins { id 'java-gradle-plugin' }\n";
    let run = |tooling: &str, settings: &str, script: &str, more: Option<(&str, &str)>| {
        let settings = format!("includeBuild('tooling')\n{settings}");
        let mut f = vec![
            ("settings.gradle", settings.as_str()),
            ("build.gradle", script),
            ("tooling/settings.gradle", ""),
            ("tooling/build.gradle", tooling),
        ];
        f.extend(more);
        open_notes(&f)
    };
    let note = |f: &str| vec![format!("{f}#1 code of the build may add dependencies")];
    let uses = "plugins { id 'my.x' }\n";
    let versioned = "plugins { id 'my.x' version '1' }\n";
    assert_eq!(run(REGISTERED, "", uses, None), note("build.gradle"));
    assert_eq!(run(REGISTERED, "", versioned, None), note("build.gradle"));
    assert!(run(REGISTERED, "", "plugins { id 'java' }\n", None).is_empty());
    let in_settings = |t| run(t, "plugins { id 'my.x' }\n", "", None);
    for tooling in [REGISTERED, ONLY] {
        let noted = vec!["settings.gradle#2 code of the build may add dependencies".to_string()];
        assert_eq!(in_settings(tooling), noted);
    }
    // Nor does anything say what a computed id is.
    let computed = "apply plugin: name\n";
    assert_eq!(run(ONLY, "", computed, None), note("build.gradle"));
    assert!(run("", "", computed, None).is_empty());
    // The class is read, and adds nothing.
    let read = (
        "buildSrc/src/main/java/org/ex/X.java",
        "class X { void apply(Project p) {} }\n",
    );
    assert!(run(REGISTERED, "", uses, Some(read)).is_empty());
}

/// What a class does counts for the script that applies its plugin: that it
/// applies a script, and a plugin by an alias. The build logic can take its
/// catalog from another folder; a script of a project cannot.
#[test]
fn a_class_counts_for_what_it_applies() {
    let run = |class: &str, script: &str| {
        let catalog = "[plugins]\nmy-conv = { id = \"my.conv\" }\n";
        !open_notes(&[
            ("settings.gradle", "includeBuild('build-logic')\n"),
            ("build.gradle", script),
            ("catalogs/libs.versions.toml", catalog),
            ("build-logic/settings.gradle", ""),
            ("build-logic/src/main/kotlin/P.kt", class),
            (
                "build-logic/src/main/kotlin/my.conv.gradle.kts",
                "dependencies { api(\"g:a:1\") }\n",
            ),
        ])
        .is_empty()
    };
    let class =
        |body: &str| format!("class P : Plugin<Project> {{ fun x(p: Project) {{ {body} }} }}\n");
    let uses = "plugins { id 'my.p' }\n";
    assert!(run(&class("p.apply(from = \"x.gradle\")"), uses));
    assert!(run(
        &class("p.pluginManager.apply(libs.plugins.my.conv.get().pluginId)"),
        uses
    ));
    assert!(run(&class("p.pluginManager.apply(id)"), uses));
    assert!(!run(&class("p.pluginManager.apply(\"java\")"), uses));
    assert!(run(&class(""), "plugins { alias(libs.plugins.my.conv) }\n"));

    // From outside, by an alias that only a catalog of another folder has.
    let noted = open_notes(&[
        ("build.gradle", "plugins { id 'my.a' }\n"),
        (
            "catalogs/libs.versions.toml",
            "[plugins]\nx = \"org.ex.x:1.0\"\n",
        ),
        (
            "buildSrc/src/main/kotlin/my.a.gradle.kts",
            "plugins { alias(libs.plugins.x) }\n",
        ),
        (
            "buildSrc/src/main/kotlin/my.b.gradle.kts",
            "dependencies { api(\"g:a:1\") }\n",
        ),
    ]);
    assert!(noted.is_empty(), "{noted:?}");
}

/// The `plugins` block also names the plugin as a dependency, so an id that
/// is not known is noted there also when the repository has no plugin.
#[test]
fn an_unknown_id_in_the_plugins_block_is_noted() {
    let run = |script: &str| open_notes(&[("build.gradle.kts", script)]).len();
    assert_eq!(run("plugins { id(NAME) }\n"), 1);
    assert_eq!(run("plugins { alias(libs.plugins.a) }\n"), 1);
    assert_eq!(run("plugins { id(\"org.ex.a\") version \"1\" }\n"), 0);
    assert_eq!(run("apply(plugin = NAME)\n"), 0);
}

/// A class that no script registers counts for the builds that have it, below
/// them or by `includeBuild`, and for no other build of the repository.
#[test]
fn build_logic_counts_for_the_builds_that_include_it() {
    let class = "class P : Plugin<Project> { fun x(p: Project) { p.dependencies.add(\"api\", \"g:a:1\") } }\n";
    let uses = "plugins { id 'org.ex.a' }\n";
    let noted = open_notes(&[
        (
            "app/settings.gradle",
            "includeBuild('../shared/build-logic')\n",
        ),
        ("app/build.gradle", uses),
        ("own/settings.gradle", ""),
        ("own/build.gradle", uses),
        ("own/buildSrc/src/main/kotlin/Q.kt", class),
        ("other/settings.gradle", ""),
        ("other/build.gradle", uses),
        ("shared/build-logic/src/main/kotlin/P.kt", class),
    ]);
    let note = |b: &str| format!("{b}/build.gradle code of the build may add dependencies");
    assert_eq!(noted, [note("app"), note("own")]);
}

/// What is registered with a class that adds nothing stays complete beside a
/// class that adds and is registered under another id.
#[test]
fn a_registered_class_does_not_count_for_other_ids() {
    let run = |script: &str| {
        !open_notes(&[
            ("build.gradle", script),
            (
                "buildSrc/build.gradle",
                "gradlePlugin { plugins { x { id = 'my.x'; implementationClass = 'P' } } }\n",
            ),
            (
                "buildSrc/src/main/kotlin/P.kt",
                "class P : Plugin<Project> { fun x(p: Project) { p.dependencies.add(\"api\", \"g:a:1\") } }\n",
            ),
        ])
        .is_empty()
    };
    assert!(run("plugins { id 'my.x' }\n"));
    assert!(!run("plugins { id 'org.ex.outside' }\n"));
}

/// A script plugin of the build is no package, by an alias as by its id.
#[test]
fn a_script_plugin_of_the_build_is_no_dependency() {
    let rows = |script: &str| -> Vec<String> {
        let f = [
            (
                "gradle/libs.versions.toml",
                "[plugins]\nmy-a = { id = \"my.a\" }\nx = { id = \"org.ex.x\", version = \"1\" }\n",
            ),
            ("build.gradle", script),
            ("buildSrc/src/main/groovy/my.a.gradle", ""),
        ];
        let f: Vec<(String, String)> = f
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let out = parse_all(&f, &[]);
        out.dependencies
            .iter()
            .map(|d| d.coordinate.name.clone())
            .collect()
    };
    assert!(rows("plugins { id 'my.a' }\n").is_empty());
    assert!(rows("plugins { alias(libs.plugins.my.a) }\n").is_empty());
    let marker = ["org.ex.x:org.ex.x.gradle.plugin"];
    assert_eq!(rows("plugins { alias(libs.plugins.x) }\n"), marker);
    assert_eq!(
        rows("plugins { id(libs.plugins.x.get().pluginId) }\n"),
        marker
    );
}

/// A `<module>` without a POM at its place is noted, also one outside of the
/// repository.
#[test]
fn a_maven_module_without_a_pom_is_noted() {
    let pom = |body: &str| {
        format!(
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>{body}</project>"
        )
    };
    let run = |module: &str| {
        let root = pom(&format!("<modules><module>{module}</module></modules>"));
        open_notes(&[("pom.xml", &root), ("b/pom.xml", &pom(""))]).len()
    };
    for (module, want) in [
        ("b", 0),
        ("./b/", 0),
        ("b/pom.xml", 0),
        ("c", 1),
        ("../b", 1),
        ("${m}", 1),
    ] {
        assert_eq!(run(module), want, "{module}");
    }
}

/// A build cannot apply the plugin that it makes itself: the one it applies
/// is from outside.
#[test]
fn a_plugin_that_the_build_makes_is_not_the_one_it_applies() {
    let run = |settings: &str| {
        open_notes(&[
            ("settings.gradle", settings),
            ("build.gradle", "plugins { id 'my.x' version '1' }\n"),
            (
                "plugin/build.gradle",
                "gradlePlugin { plugins { x { id = 'my.x'; implementationClass = 'org.ex.X' } } }\n",
            ),
        ])
    };
    assert!(run("include 'plugin'\n").is_empty());
    assert_eq!(
        run("includeBuild 'plugin'\n"),
        ["build.gradle#1 code of the build may add dependencies"]
    );
}

/// A catalog can have another name than its file, and a place of its own.
#[test]
fn a_catalog_that_settings_name_is_read() {
    let run = |settings: &str| -> (Vec<String>, usize) {
        let f = [
            ("settings.gradle.kts", settings),
            (
                "gradle/pinned-libs.versions.toml",
                "[libraries]\na = \"g:a:1\"\n[plugins]\nx = \"org.ex.x:1\"\n",
            ),
            (
                "svc/build.gradle.kts",
                "plugins { alias(pinned.plugins.x) }\ndependencies { api(pinned.a) }\n",
            ),
        ];
        let f: Vec<(String, String)> = f
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let out = parse_all(&f, &[]);
        let rows = out.dependencies.iter().map(|d| d.coordinate.name.clone());
        let mut rows: Vec<String> = rows.collect();
        rows.sort();
        let open = |d: &&Diagnostic| d.message.starts_with(crate::model::not_in_full::PREFIX);
        (rows, out.diagnostics.iter().filter(open).count())
    };
    let named = |from: &str| {
        run(&format!(
            "dependencyResolutionManagement {{\n  versionCatalogs {{\n    create(\"pinned\") {{\n      from({from})\n    }}\n  }}\n}}\n"
        ))
    };
    let rows = vec![
        "g:a".to_string(),
        "org.ex.x:org.ex.x.gradle.plugin".to_string(),
    ];
    assert_eq!(
        named("files(\"gradle/pinned-libs.versions.toml\")"),
        (rows, 0)
    );
    // One that is not in the repository.
    assert_eq!(named("\"org.ex:catalog:1\"").1, 1);
    assert_eq!(named("files(\"gradle/gone.versions.toml\")").1, 1);
}

/// The packages of the project in the folder `dir`, and whether anything is
/// noted for it.
fn read_for(files: &[(&str, &str)], dir: &str) -> (Vec<String>, bool) {
    let owned: Vec<(String, String)> = files
        .iter()
        .map(|(p, t)| ((*p).to_string(), (*t).to_string()))
        .collect();
    let out = parse_all(&owned, &[]);
    let of = |d: &&Dependency| out.modules[d.module.0 as usize].path == dir;
    let rows = out.dependencies.iter().filter(of);
    let rows = rows.map(|d| d.coordinate.name.clone()).collect();
    let script = format!("{dir}/build.gradle");
    let script = script.trim_start_matches('/');
    let noted = open_notes(files).iter().any(|n| n.starts_with(script));
    (rows, noted)
}

/// A filter that takes a project out counts, up to the number of filters and
/// the length of one that are looked at. After that it takes none out.
#[test]
fn filters_over_the_cap_take_no_project_out() {
    let class = "class Adds { void apply(p) { p.dependencies.add('api', 'g:a:1') } }\n";
    let run = |script: &str| {
        let f = [
            ("settings.gradle", ""),
            ("build.gradle", script),
            ("a/build.gradle", ""),
            ("buildSrc/src/main/groovy/Adds.groovy", class),
        ];
        read_for(&f, "a")
    };
    let one = "configure(subprojects.filter { it.name != 'a' }) { apply plugin: 'my.adds' }\n";
    let max = super::gradle::MAX_FILTERS;
    assert!(!run(&one.repeat(max)).1);
    assert!(run(&one.repeat(max + 1)).1);

    let filter = |more: usize| {
        let more = " && it.path != ':x'".repeat(more);
        run(&format!(
            "configure(subprojects.filter {{ it.name != 'a'{more} || true }}) {{ dependencies {{ api 'g:a:1' }} }}\n"
        ))
        .0
    };
    let and = "configure(subprojects.filter { it.name != 'a' }) { dependencies { api 'g:a:1' } }\n";
    assert!(run(and).0.is_empty());
    // The `||` is seen, and then it is behind the cap.
    for more in [0, 10, 100] {
        assert_eq!(filter(more), ["g:a"], "{more}");
    }
}

/// Convention scripts that apply each other are read, and noted beyond a depth.
#[test]
fn a_chain_of_convention_scripts_is_read_or_noted() {
    let run = |n: usize| {
        let mut f: Vec<(String, String)> = (0..n)
            .map(|i| {
                (
                    format!("buildSrc/src/main/groovy/c{i}.gradle"),
                    format!("apply plugin: 'c{}'\n", i + 1),
                )
            })
            .collect();
        f.push((
            format!("buildSrc/src/main/groovy/c{n}.gradle"),
            "dependencies { api 'g:a:1' }\n".into(),
        ));
        f.push(("build.gradle".into(), "apply plugin: 'c0'\n".into()));
        let f: Vec<(&str, &str)> = f.iter().map(|(p, t)| (p.as_str(), t.as_str())).collect();
        read_for(&f, "")
    };
    let max = Limits::DEFAULT.max_indirection;
    assert_eq!(run(max), (vec!["g:a".to_string()], false));
    for n in [max + 1, max + 2, 3 * max] {
        assert_eq!(run(n), (vec!["g:a".to_string()], true), "{n}");
    }
}

/// `subprojects` of a build with one project here: what it declares is not
/// dropped for want of another.
#[test]
fn what_is_for_subprojects_stays_when_there_are_none() {
    let rows = (
        "buildSrc/src/main/groovy/rows.gradle",
        "dependencies { api 'g:a:1' }\n",
    );
    let root = ("build.gradle", "subprojects { apply plugin: 'rows' }\n");
    let left = vec!["g:a".to_string()];
    assert_eq!(read_for(&[root, rows], "").0, left);
    let both = [root, rows, ("a/build.gradle", "")];
    assert!(read_for(&both, "").0.is_empty());
    assert_eq!(read_for(&both, "a").0, left);
}

/// Length and depth hide nothing: a long condition, blocks deeper than are
/// read, and notations in each other.
#[test]
fn a_declaration_behind_a_cap_is_noted() {
    let long = format!("if (x{}) implementation('g:a:1')", " && x".repeat(400));
    let long = format!("dependencies {{\n    {long}\n}}\n");
    assert!(noted("build.gradle", &long, &[]));
    let deep = |n: usize| {
        let (open, close) = ("if (x) {\n".repeat(n), "}\n".repeat(n));
        let s = format!("{open}dependencies {{\n    api 'g:a:1'\n}}\n{close}");
        read_for(&[("build.gradle", &s)], "")
    };
    assert_eq!(deep(10), (vec!["g:a".to_string()], false));
    assert_eq!(deep(4 * Limits::DEFAULT.max_nesting), (vec![], true));
    let nested = |n: usize| {
        let (open, close) = ("platform(".repeat(n), ")".repeat(n));
        let s = format!("dependencies {{\n    api({open}'g:a:1'{close})\n}}\n");
        read_for(&[("build.gradle", &s)], "")
    };
    assert_eq!(nested(3), (vec!["g:a".to_string()], false));
    assert_eq!(nested(100), (vec![], true));
}

/// A notation that gives no row says so, or has one without a usable name.
#[test]
fn a_notation_without_a_row_is_noted() {
    let run = |s: &str| {
        let script = format!("dependencies {{\n    {s}\n}}\n");
        let f = [
            ("build.gradle.kts", script.as_str()),
            (
                "gradle/libs.versions.toml",
                "[libraries]\na = \"g:a:1\"\n[bundles]\nb = [\"a\", \"gone\"]\n[plugins]\nx = \"org.x:1\"\n",
            ),
        ];
        let owned: Vec<(String, String)> = f
            .iter()
            .map(|(p, t)| (p.to_string(), t.to_string()))
            .collect();
        let open = parse_all(&owned, &[])
            .dependencies
            .iter()
            .any(|d| matches!(d.target, Resolution::Unresolved { .. }));
        open || !open_notes(&f).is_empty()
    };
    for s in [
        "implementation(npm(\"left\", \"1\"))",
        "implementation(dependencyNotation = \"g:a:1\")",
        "implementation(libs.bundles.b)",
        "implementation(libs.plugins.gone)",
        "implementation(libs.versions.a)",
        "implementation(platform())",
        "implementation({ make() })",
    ] {
        assert!(run(s), "{s}");
    }
    for s in [
        "implementation(libs.a)",
        "implementation(files(\"a.jar\"))",
        "implementation(libs.plugins.x)",
        "implementation(libs.plugins.x.markerCoordinates)",
    ] {
        assert!(!run(s), "{s}");
    }
}

/// A name in a `dependencies` block is read with its own last value.
#[test]
fn a_notation_by_name_is_the_last_one_given() {
    let run = |second: &str| {
        let s = format!(
            "dependencies {{\n    val bom = platform(\"g:a:1\")\n    api(bom)\n}}\ndependencies {{\n    val bom = {second}\n    api(bom)\n}}\n"
        );
        let (mut rows, _) = read_for(&[("build.gradle.kts", &s)], "");
        rows.sort();
        rows
    };
    assert_eq!(run("platform(\"g:b:1\")"), ["g:a", "g:b"]);
    assert_eq!(run("other"), ["bom", "g:a"]);
}

/// A note that something is missing is kept although the file has more notes
/// than are kept.
#[test]
fn a_file_with_many_notes_keeps_the_one_that_counts() {
    // Two notes for each row.
    let odd: String = (0..30)
        .map(|i| format!("    odd{i} \"g:a:$v\"\n"))
        .collect();
    let script = format!("dependencies {{\n{odd}    implementation npm('x', '1')\n}}\n");
    let file = SourceFile {
        path: "build.gradle".into(),
        blob_oid: "a".repeat(40),
        kind: crate::parser::FileKind::Manifest,
        bytes: script.into_bytes(),
    };
    let snapshot = crate::model::SnapshotId {
        repo_id: "h/r".into(),
        ref_name: "refs/heads/main".into(),
        commit: "c".repeat(40),
    };
    let kept = |max: usize| {
        let out = JvmParser.parse(&ParseInput {
            snapshot: &snapshot,
            files: std::slice::from_ref(&file),
            gitlinks: &[],
            unread: &[],
            symlinks: &[],
            superproject_url: "",
            limits: &Limits {
                max_facts_per_file: max,
                ..Limits::DEFAULT
            },
        });
        let open = |d: &&Diagnostic| d.message.starts_with(crate::model::not_in_full::PREFIX);
        out.diagnostics.iter().filter(open).count()
    };
    assert_eq!(kept(1000), 1);
    assert_eq!(kept(40), 1);
}

/// A plugin whose id is put together can have any id. Its class counts for
/// every id that nothing explains, also when another script gives the class a
/// plain id; without a class that was read, every such id is noted.
#[test]
fn a_plugin_without_a_plain_id_can_be_any() {
    let class = (
        "buildSrc/src/main/kotlin/P.kt",
        "class P : Plugin<Project> { fun x(p: Project) { p.dependencies.add(\"api\", \"g:a:1\") } }\n",
    );
    let block = |id: &str| format!("x {{ id = {id}; implementationClass = 'P' }}\n");
    let run = |plugins: &str, uses: &str, class: Option<(&str, &str)>| {
        let made = format!("gradlePlugin {{ plugins {{\n{plugins}}} }}\n");
        let mut f = vec![("build.gradle", uses), ("buildSrc/build.gradle", &made)];
        f.extend(class);
        open_notes(&f).len()
    };
    let (plain, computed) = (block("'my.x'"), block("\"$group.x\""));
    let both = format!("{plain}{computed}");
    let other = "plugins { id 'org.ex.other' }\n";
    let java = "plugins { id 'java' }\n";
    assert_eq!(run(&plain, other, Some(class)), 0);
    assert_eq!(run(&computed, other, Some(class)), 1);
    assert_eq!(run(&both, other, Some(class)), 1);
    assert_eq!(run(&computed, other, None), 1);
    assert_eq!(run(&plain, other, None), 0);
    assert_eq!(run(&both, java, Some(class)), 0);
    // An id that is given later, elsewhere.
    let later = "}\nplugins.named('x') { id = 'my.y' }\n x {";
    let uses = "plugins { id 'my.y' }\n";
    assert_eq!(run(&format!("{plain}{later}\n}}"), uses, Some(class)), 1);
    // A person of a POM is no plugin.
    let person = "}}\npublishing { pom { developer { id = name } } }\nx { y {\n";
    assert_eq!(run(person, other, None), 0);
}

/// What the rule looks for beyond the forms in [`super::forms`]: each of
/// these is noted for a reason of its own.
#[test]
fn code_that_may_add_a_dependency_is_noted() {
    for s in [
        // A function of the script with the name of a declaration.
        "def lib(n) { other n }\ndependencies {\n    lib 'g:a:1'\n}\n",
        "ext.lib = { n -> other n }\ndependencies {\n    lib 'g:a:1'\n}\n",
        // Brackets or quotes that do not pair.
        "dependencies {\n    api 'g:a:1'\n}\n)\n",
        "dependencies {\n    api 'g:a:1\n}\n",
        "x(\ndependencies {\n    api 'g:a:1'\n}\n",
        // By reference, by a computed name, and by functions elsewhere.
        "libs.each(this.&implementation)\n",
        "kaptTest libs.left\n",
        "def f(DependencyHandler h) { more(h) }\n",
        "more(DependencyHandlerScope.of(x))\n",
        "DependencyFactory f\n",
        "dependencies {\n    [1].each { def x = attribute(libs.left) }\n}\n",
        "dependencies {\n    api \\\n        'g:a:1'\n}\n",
        "pattern.compile('a:b')\n",
        "classpath(\"$x\")\n",
        "runtime('a:b')\n",
        "xs.each { provided it }\n",
        "project.property('dependencies').more(x)\n",
        "names.add 'x', y\n",
        "dependencies.add(name, sourceSets.main.output)\n",
        "dependencies.add('api', x, sourceSets)\n",
        "dependencies.add('api', left.sourceSets)\n",
        "dependencies.more('api', sourceSets.main.output)\n",
        "getDependencies().more(x)\n",
        "kspJvm(libs.left)\n",
        "configurations.api.more \\\n    libs.left\n",
        "h.\"$name\"('g:a:1')\n",
        "h.\"$name\" 'g:a:1'\n",
        "addTo(\"api\", x)\nh.add(name, x)\n",
        "addAll('org.ex:left:1')\n",
        "evaluate(more)\n",
        "apply options\n",
        "apply(options)\n",
        "project.apply(options.more)\n",
        "dependencies {\n    confs[0]('g:a:1')\n}\n",
        "dependencies {\n    (conf)('g:a:1')\n}\n",
        // In the options of a declaration, in a string, behind an escape,
        // and beside a file.
        "dependencies {\n    api('g:b:1') { api 'g:a:1' }\n}\n",
        "dependencies {\n    api('g:b:1') { addMore(this) }\n}\n",
        "x = \"${project.dependencies.add('api', 'g:a:1')}\"\n",
        "x { \\u0061pi 'g:a:1' }\n",
    ] {
        assert!(noted("build.gradle", s, &[]), "{s}");
    }
    for s in [
        "x = ~/it's (/\ndependencies {\n    api 'g:a:1'\n}\n",
        "x)\n",
        "dependencies { api 'g:a:1' }\nmore(libs.left)\nmore libs.left\n",
        "dependencies.add('api', sourceSets.main.output)\n",
        "getDependencies().size()\n",
        "dependencies {\n    api 'g:a:1', { attribute(X, 'y') }\n}\n",
        "implementation()\n",
        "compile('x')\n",
        "configurations.detachedConfiguration()\n",
        "x.evaluate(y)\n",
        "tasks.getByName('dependencies')\n",
        "xs.each { names.add it }\nf(a, b)\n",
        "names.add(x)\nf(a, b)\n",
        "def f = a & api\ndef g = a ? b :api\n",
        "def implementation(n) { x }\n",
        "f(x[0])\ndependencies {\n    api('g:a:1')\n}\nmore(libs.left)\n",
        "tasks.named('dependencies') { }\n",
        "artifacts.add('archives', jar)\n",
        "options.compilerArgs.add('-Xlint')\n",
        "Pattern.compile('a:b')\n",
        "kotlin { explicitApi() }\n",
        "x = \"${api} (${project.name})\"\n",
        "dependencies {\n    api('g:a:1') { exclude group: 'x'; version { strictly '1' }; because 'y' }\n}\n",
        "configurations.all { resolutionStrategy { force 'org.ex:left:1' } }\n",
        "spec.apply(action)\n",
        "apply(plugin: 'java')\n",
        "tasks.register('x', JavaExec) { classpath(sourceSets.main.runtimeClasspath) }\n",
        "dependencies {\n    constraints { api('org.ex:left:1') { because 'x' } }\n}\n",
        "dependencies {\n    if (project.hasProperty('x')) {\n        api 'g:a:1'\n    }\n}\n",
        "def v = '1'\nv = '2'\ndependencies {\n    api \"g:a:$v\"\n}\n",
    ] {
        assert!(!noted("build.gradle", s, &[]), "{s}");
    }
    let rows = |s: &str| read_for(&[("build.gradle", s)], "").0;
    assert_eq!(rows("dependencies { api 'g:\\u0061:1' }\n"), ["g:a"]);
    // A keyword is no configuration.
    assert!(rows("dependencies { switch (x) { } }\n").is_empty());
    let files = rows("dependencies { api files('a.jar') + make('g:a:1') }\n");
    assert_eq!(files.len(), 1);
    // A convention script that configures other projects.
    let conv = |s: &str| {
        let f = [
            ("build.gradle", ""),
            ("a/build.gradle", "apply plugin: 'c'\n"),
            ("buildSrc/src/main/groovy/c.gradle", s),
        ];
        open_notes(&f).len()
    };
    assert_eq!(conv("dependencies { api 'g:a:1' }\n"), 0);
    assert_eq!(
        conv("rootProject.subprojects { dependencies { api 'g:a:1' } }\n"),
        2
    );
    let case = "dependencies {\n    switch (x) { case 1: api('g:a:1') }\n}\n";
    assert_eq!(conv(case), 1);
    // The catalog of the build by code, a class beside a build that is not
    // read, and a build that a settings plugin includes.
    let settings = |s: &str| open_notes(&[("settings.gradle", s)]).len();
    let catalog = |s: &str| {
        settings(&format!(
            "dependencyResolutionManagement {{ versionCatalogs {{ libs {{ {s} }} }} }}\n"
        ))
    };
    assert_eq!(catalog("library('a', 'g:a:1')"), 1);
    assert_eq!(catalog("from('org.ex:catalog:1')"), 0);
    let hidden =
        |settings: (&str, &str), uses: &str| open_notes(&[settings, ("build.gradle", uses)]).len();
    let outside = ("settings.gradle", "includeBuild '../other'\n");
    assert_eq!(hidden(outside, "apply plugin: org.ex.LeftPlugin\n"), 1);
    assert_eq!(hidden(outside, "apply plugin: 'java'\n"), 0);
    let loops = ("settings.gradle", "['a'].each { includeBuild(it) }\n");
    assert_eq!(hidden(loops, "plugins { id 'org.ex.left' }\n"), 1);
    // The usual name of a build of plugins, and nothing in it that was read.
    let logic = |script: Option<(&str, &str)>| {
        let mut f = vec![
            ("settings.gradle", "includeBuild 'build-logic'\n"),
            ("build.gradle", "plugins { id 'org.ex.left' }\n"),
            ("build-logic/build.gradle", "plugins { id 'scala' }\n"),
        ];
        f.extend(script);
        open_notes(&f).len()
    };
    assert_eq!(logic(None), 1);
    let left = ("build-logic/src/main/groovy/org.ex.left.gradle", "");
    assert_eq!(logic(Some(left)), 0);
    let f = [
        ("settings.gradle", "plugins { id 'base' }\n"),
        ("gradle/x.settings.gradle", "includeBuild 'other'\n"),
        ("build.gradle", "plugins { id 'org.ex.left' }\n"),
    ];
    assert_eq!(open_notes(&f).len(), 1);
    // The build file of a project that is moved or has another name.
    let file = "rootProject.children.each { it.buildFileName = \"${it.name}.gradle\" }\n";
    for (more, want) in [
        ("", 0),
        ("project(':a').projectDir = file('x/a')\n", 0),
        ("project(':a').projectDir = file('x/b')\n", 1),
        ("project(':a').name = 'b'\n", 1),
    ] {
        assert_eq!(
            settings(&format!("include 'a'\n{more}{file}")),
            want,
            "{more}"
        );
    }
    assert_eq!(settings("project(':a').buildFileName = 'a.gradle'\n"), 0);
    assert_eq!(settings("project(':a').buildFileName = 'b.gradle'\n"), 1);
    assert_eq!(
        settings("project(':a').buildFileName = 'build.gradle.kts'\n"),
        0
    );
}

/// What a `dependencies` block does with a function, an operator or a
/// property that is not known is noted, also where only a value is wanted.
#[test]
fn a_block_is_silent_only_on_what_is_understood() {
    let block = |s: &str| format!("dependencies {{\n    {s}\n}}\n");
    for s in [
        "def d = shade(libs.left)",
        "def v = compute('x')\n    api \"g:a:$v\"",
        "ext.d = shade(libs.left)",
        "if (shade(libs.left)) { }",
        "api \"g:a:${shade(libs.left)}\"",
        "conf << libs.left",
        "helper.left = libs.left",
        "left = libs.left",
        "addsLeft",
        "if (x) { } else addsLeft",
        "xs.each(this.&shade)",
        "Left.get(libs.left)",
        "helper.get(delegate)",
        "helper.get(x, this)",
        "x['a'] = libs.left",
        "println(dependency('g:a:1'))",
        "def d = thing { y }",
        "def d = thing(libs.left) { y }",
        "apply more",
        "def d = new Left(this)",
        "def d = new Left(x, project)",
        "addsLeft; api 'g:a:1'",
        "x.addsLeft; api 'g:a:1'",
        "xs.findAll { addsLeft }",
        "xs.findAll { true }.each { addsLeft }",
        "(a, b) = libs.left",
        "xs.each(addIt)",
        "xs.each addIt",
        "xs*.more(libs.left)",
        "(conf)(libs.left)",
        "ext.shade(libs.left)",
        "def f = files(shade(libs.left))",
    ] {
        assert!(noted("build.gradle", &block(s), &[]), "{s}");
    }
    // A function of the script with the name of a harmless one, one that a
    // version comes from, and one that gets a package.
    let own = |f: &str, s: &str| format!("def {f}(x) {{ more x }}\n{}", block(s));
    assert!(noted(
        "build.gradle",
        &own("files", "files(libs.left)"),
        &[]
    ));
    assert!(noted(
        "build.gradle",
        &own("file", "def v = file(libs.left)"),
        &[]
    ));
    let version = own("ver", "api \"g:a:${ver('a')}\"");
    assert!(!noted("build.gradle", &version, &[]));
    let package = own("ver", "api \"g:a:${ver('g:b')}\"");
    assert!(noted("build.gradle", &package, &[]));
    for s in [
        "def v = '1'\n    v = '2'\n    api \"g:a:$v\"",
        "ext.v = '1'\n    ext['w'] = '2'",
        "def (a, b) = ['1', '2']",
        "Foo v = x",
        "def x = a & b",
        "def m = [:]\n    m['a'] = '1'",
        "extra['a'] = '1'",
        "def t = String::trim",
        "def c = Foo::class",
        "for (x in y) { break }",
        "xs.findAll { it }",
        "apply plugin: 'java'",
        "def d = new Left(x.project)",
        "def x = 1\n    x\n        .toString()",
        "xs.each({ api it })",
        "xs.each() { api it }",
        "logger?.info('x')",
        "providers.of(X).other()",
        "providers.all[0].other(1)",
        "def f = file(project.name)",
        "def f = file(x, project.name)",
        "def os = System.getProperty('os.name').toLowerCase()",
        "def f = file('a.jar').exists()",
        "if (JavaVersion.current() == JavaVersion.VERSION_1_8) { api 'g:a:1' }",
        "api('g:a:1') { transitive = false; changing = true }",
        "['a', 'b'].findAll { it.enabled }.each { api \"g:a:$it\" }",
        "api(['a', 'b'].collect { it.name })",
        "attributesSchema { attribute(Usage.USAGE_ATTRIBUTE) }",
        "registerTransform(Unzip) { from.attribute(X, 'a') }",
        "return",
    ] {
        assert!(!noted("build.gradle", &block(s), &[]), "{s}");
    }
    let kotlin = |s: &str| noted("build.gradle.kts", &block(s), &[]);
    assert!(kotlin("val d = shade(libs.left)"));
    assert!(kotlin("listOf(1).forEach(::shade)"));
    assert!(!kotlin(
        "attribute(Usage::class)\n".trim_start_matches("attribute")
    ));
    assert!(!kotlin("registerTransform(Unzip::class) { }"));
}

/// The jar of the Shadow plugin has a block of the same name, for filters.
#[test]
fn the_filter_of_a_fat_jar_is_no_declaration() {
    for s in [
        "shadowJar { dependencies { exclude(dependency('g:a:1')) } }\n",
        "shadowJar {\n    dependencies {\n        include(dependency('g:a:.*'))\n        exclude(project(':b'))\n    }\n}\n",
        "tasks.named('shadowJar') { dependencies { exclude(dependency('g:a')) } }\n",
    ] {
        assert!(!noted("build.gradle", s, &[]), "{s}");
    }
    let s = "shadowJar { dependencies { def x = dependency('g:a:1') } }\n";
    assert!(noted("build.gradle", s, &[]));
    let s = "dependencies { def x = dependency('g:a:1') }\n";
    assert!(noted("build.gradle", s, &[]));
}

/// A test suite has its framework from Gradle: nothing names it, so the
/// suite is noted. Reading a suite, or setting its tasks, is not.
#[test]
fn a_test_suite_with_a_framework_is_noted() {
    let suite = |s: &str| format!("testing {{ suites {{ test {{ {s} }} }} }}\n");
    for s in [
        "useJUnitJupiter('5.10.0')",
        "useJUnitJupiter()",
        "useJUnit('4.13')",
        "useJUnit()",
        "useSpock()",
        "useKotlinTest()",
        "useTestNG('7')",
        "more(libs.left)",
        "more libs.left",
        "def d = more(libs.left)",
        "more { x }",
        "if (x) { more(libs.left) }",
        "dependencies { implementation.bundle(libs.bundles.x) }",
    ] {
        assert!(noted("build.gradle", &suite(s), &[]), "{s}");
    }
    for s in [
        "dependencies { implementation 'g:a:1' }",
        "targets { all { testTask.configure { useJUnitPlatform(); shouldRunAfter(x) } } }",
        "def d = 1; if (x) { }",
        "targets.configureEach { testTask { maxHeapSize = '1g' } }",
        "testType = 'x'",
        "sources { java { srcDir('x') } }",
    ] {
        assert!(!noted("build.gradle", &suite(s), &[]), "{s}");
    }
    let rows = read_for(
        &[(
            "build.gradle",
            &suite("dependencies { implementation 'g:a:1' }"),
        )],
        "",
    );
    assert_eq!(rows, (vec!["g:a".to_string()], false));
    for s in [
        "def s = testing.suites\n",
        "def s = testing\n",
        "f(testing)\n",
        "testing.suites.test.useJUnit()\n",
        "s.useJUnit('4.13')\n",
        "s.useJUnit libs.versions.junit\n",
        "testing { more(libs.left) }\n",
        "testing { more<X>() }\n",
        "testing { if (x) { suites { register('x', JvmTestSuite) } } }\n",
        "testing { suites { x = more(libs.left) } }\n",
        "testing { suites { matching { it.name == 'x' }.all { useJUnit() } } }\n",
    ] {
        assert!(noted("build.gradle", s, &[]), "{s}");
    }
    for s in [
        "testNG.suites(\"a.xml\")\n",
        "suites(\"a.xml\")\n",
        "testing { if (x) { suites { test { } } } }\n",
        "x(testing: 1)\n",
        "tasks.test { useJUnit { includeCategories(\"x\") } }\n",
        "tasks.test { useJUnit({ x }) }\n",
        "testClassesDirs = testing.suites.test.sources.output.classesDirs\n",
        "val test = testing.suites.named<JvmTestSuite>(\"test\")\n",
        "tasks.test { useJUnit() }\n",
        "tasks.test { useTestNG { suites(\"a.xml\") } }\n",
        "import org.gradle.testing.base.TestingExtension\n",
        "tasks.test { useJUnitPlatform() }\n",
    ] {
        assert!(!noted("build.gradle.kts", s, &[]), "{s}");
    }
}

/// A configuration takes dependencies by a method too; what only sets it up
/// is not noted.
#[test]
fn a_method_of_a_configuration_that_is_not_known_is_noted() {
    for s in [
        "configurations.api.fromDependencyCollector(x)\n",
        "configurations.api.more(libs.left)\n",
        "configurations { api { more(libs.left) } }\n",
        "configurations.api { more(libs.left) }\n",
        "project.configurations.api { more(libs.left) }\n",
        "configurations { api { if (x) { more(libs.left) } } }\n",
        "configurations { api.more libs.left }\n",
        "configurations?.api?.more(libs.left)\n",
        "configurations.api!!.more(libs.left)\n",
        "configurations.named('api').get().more(libs.left)\n",
        "configurations.all { }.more(libs.left)\n",
        "configurations.each[0].more(libs.left)\n",
        "configurations['api'].all { }.more(libs.left)\n",
        "configurations.all { c -> c.more(libs.left) }\n",
    ] {
        assert!(noted("build.gradle", s, &[]), "{s}");
    }
    for s in [
        "configurations { api.extendsFrom(compile); own; other { canBeResolved = false } }\n",
        "configurations.all { exclude group: 'x'; resolutionStrategy { cacheChangingModulesFor 0, 'seconds' } }\n",
        "configurations.all { resolutionStrategy.eachDependency { d -> d.useVersion('1') } }\n",
        "configurations.api { outgoing.artifact(jar) { builtBy(x) } }\n",
        "configurations.api.files.collect { it.name }.join(':')\n",
        "def c = configurations['api']\nmore(libs.left)\n",
        "configurations.set([project.configurations.api])\n",
        "configurations.api { attributes { attribute(X, objects.named(Y, 'z')) } }\n",
        "configurations.matching { it.name == 'x' }.all { it.extendsFrom(y) }\n",
    ] {
        assert!(!noted("build.gradle", s, &[]), "{s}");
    }
}

/// The rows of a block go to the project that has it. In a function, in a
/// closure that is kept or on a value that is not known, no project has.
#[test]
fn a_block_for_a_project_that_is_not_known_is_noted() {
    for s in [
        "def f(p) { p.dependencies { api 'g:a:1' } }; f(project(':svc'))\n",
        "def f(p) {\n    p.dependencies {\n        api 'g:a:1'\n    }\n}\nf(project(':svc'))\n",
        "def f = { dependencies { api 'g:a:1' } }\n",
        "project(':svc').with { dependencies { api 'g:a:1' } }\n",
        "project(':svc').plugins.withId('x') { dependencies { api 'g:a:1' } }\n",
        "it.dependencies { api 'g:a:1' }\n",
        "project(':svc').with { testing { suites { test { dependencies { api 'g:a:1' } } } } }\n",
        "thing { kotlin { sourceSets { jvmMain.dependencies { api 'g:a:1' } } } }\n",
        "jvmMain.dependencies { api 'g:a:1' }\n",
        "configurations { own { dependencies { api 'g:a:1' } } }\n",
        "with(p) { dependencies { api 'g:a:1' } }\n",
        "with(project.other) { dependencies { api 'g:a:1' } }\n",
        "p.with { dependencies { api 'g:a:1' } }\n",
        "project.a.with { dependencies { api 'g:a:1' } }\n",
        "x = dependencies { api 'g:a:1' }\n",
        "String afterEvaluate(p) { dependencies { api 'g:a:1' } }\n",
        "def each = { x }\neach { dependencies { api 'g:a:1' } }\n",
        "xs[0].plugins.withId('x') { dependencies { api 'g:a:1' } }\n",
        "xs.all { }.plugins.withId('x') { dependencies { api 'g:a:1' } }\n",
        "each { it.dependencies { api 'g:a:1' } }\n",
        "x.afterEvaluate { it.dependencies { api 'g:a:1' } }\n",
        "subprojects { Project p -> it.dependencies { api 'g:a:1' } }\n",
        "subprojects { p -> it.dependencies { api 'g:a:1' } }\n",
        "subprojects { String n -> n.dependencies { api 'g:a:1' } }\n",
        "[1].each { Project p -> p.dependencies { api 'g:a:1' } }\n",
        "[1].each { p: Project -> p.dependencies { api 'g:a:1' } }\n",
        "xs[0].dependencies { api 'g:a:1' }\n",
        "xs.all { }.project.dependencies { api 'g:a:1' }\n",
        "rootProject.thing.dependencies { api 'g:a:1' }\n",
        "thing.project.dependencies { api 'g:a:1' }\n",
        "project(':svc').buildscript.dependencies { api 'g:a:1' }\n",
        "subprojects(x).dependencies { api 'g:a:1' }\n",
        "thing('x', { dependencies { api 'g:a:1' } })\n",
        "thing({ dependencies { api 'g:a:1' } })\n",
        "def afterEvaluate(p) { dependencies { api 'g:a:1' } }\n",
        "def each = { x }\n[1].each { dependencies { api 'g:a:1' } }\n",
        "thing { dependencies { api 'g:a:1' } }\n",
    ] {
        assert!(noted("build.gradle", s, &[]), "{s}");
    }
    for s in [
        "project.dependencies { api 'g:a:1' }\n",
        "subprojects { p -> p.dependencies { api 'g:a:1' } }\n",
        "subprojects { Project p -> p.dependencies { api 'g:a:1' } }\n",
        "subprojects { it.dependencies { api 'g:a:1' } }\n",
        "subprojects { afterEvaluate { dependencies { api 'g:a:1' } } }\n",
        "project(':svc') { dependencies { api 'g:a:1' } }\n",
        "project(':svc').dependencies { api 'g:a:1' }\n",
        "plugins.withId('java') { dependencies { api 'g:a:1' } }\n",
        "project.plugins.withId('java') { dependencies { api 'g:a:1' } }\n",
        "buildscript { dependencies { classpath 'g:a:1' } }\n",
        "kotlin { sourceSets { jvmMain.dependencies { api 'g:a:1' } } }\n",
        "kotlinExtension.sourceSets.a.dependencies { api 'g:a:1' }\n",
        "sourceSets.a.dependencies { api 'g:a:1' }\n",
        "with(project) { dependencies { api 'g:a:1' } }\n",
        "with(this) { dependencies { api 'g:a:1' } }\n",
        "with({ dependencies { api 'g:a:1' } })\n",
        "this.with() { dependencies { api 'g:a:1' } }\n",
        "afterEvaluate { it.dependencies { api 'g:a:1' } }\n",
        "project.afterEvaluate { p -> p.dependencies { api 'g:a:1' } }\n",
        "subprojects { p: Project -> p.dependencies { api 'g:a:1' } }\n",
        "project?.dependencies { api 'g:a:1' }\n",
        "subprojects*.dependencies { api 'g:a:1' }\n",
        "project.buildscript.dependencies { classpath 'g:a:1' }\n",
        "afterEvaluate({ dependencies { api 'g:a:1' } })\n",
        "plugins.withId('x', { dependencies { api 'g:a:1' } })\n",
        "if (x) { project.with { dependencies { api 'g:a:1' } } }\n",
    ] {
        assert!(!noted("build.gradle", s, &[]), "{s}");
    }
    // The script of one project adds to another: that one is noted too, and
    // a third one only when it can be any.
    let at = |s: &str| -> Vec<String> {
        let f = [
            ("settings.gradle", "include 'a', 'svc', 'c'\n"),
            ("build.gradle", ""),
            ("a/build.gradle", s),
            ("svc/build.gradle", ""),
            ("c/build.gradle", ""),
        ];
        let notes = open_notes(&f).into_iter();
        let mut at: Vec<String> = notes
            .filter_map(|n| n.split(['/', ' ']).next().map(str::to_string))
            .collect();
        at.sort();
        at
    };
    assert_eq!(
        at("def f(p) { p.dependencies { api 'g:a:1' } }\nf(project(':svc'))\n"),
        ["a", "svc"]
    );
    assert_eq!(
        at("[project(':svc')].each { it.dependencies.add('api', x) }\n"),
        ["a", "svc"]
    );
    let any = at("rootProject.subprojects { it.dependencies.add('api', x) }\n");
    assert_eq!(any, ["a", "build.gradle", "c", "svc"]);
    for of in [
        "project(path)",
        "project(\":$n\")",
        "project(':' + n)",
        "findProject(n)",
    ] {
        let s = format!("{of}.dependencies.add('api', x)\n");
        assert_eq!(at(&s), ["a", "build.gradle", "c", "svc"], "{s}");
    }
    // Only read there.
    let read = "dependencies.add('api', x)\ndependsOn(project(':svc').tasks.jar)\n";
    assert_eq!(at(read), ["a"]);
    assert_eq!(
        at("dependencies.add('api', project(':svc'))\nparent.version\n"),
        ["a"]
    );
}

/// The work on the places of a script grows with it, however deep they are
/// or however long one chain or line is.
#[test]
fn the_work_on_the_places_grows_with_the_script() {
    let steps = |s: &str| {
        crate::work::steps_of(|| {
            std::hint::black_box(noted("a/build.gradle", s, &[]));
        })
    };
    let nest = |a: &str, b: &str, n: usize| format!("{}{}", a.repeat(n), b.repeat(n));
    let forms: [(&str, &dyn Fn(usize) -> String); 15] = [
        ("closures", &|n| nest("if (x) { ", "}", n)),
        ("arguments", &|n| nest("f(1, { ", "})", n)),
        ("projects", &|n| nest("rootProject.each { ", "}", n)),
        ("chain", &|n| {
            format!("configurations{}\n", ".all { }.get()".repeat(n))
        }),
        ("types", &|n| format!("x{} {{ }}\n", "<a".repeat(n))),
        ("suites", &|n| {
            format!("testing {{ suites {{ {} }} }}\n", "test { } ".repeat(n))
        }),
        ("template", &|n| {
            format!("dependencies {{ api \"${{{}}}\" }}\n", "get(".repeat(n))
        }),
        ("names", &|n| {
            format!("dependencies {{ {} }}\n", "def a = b.c; ".repeat(n))
        }),
        ("values", &|n| "ext.a = 'b'\n".repeat(n)),
        ("loops", &|n| "for (a in b) ".repeat(n)),
        ("parameters", &|n| nest("a.each { b, c -> ", "}", n)),
        ("bound", &|n| {
            let each = "a.each { b ->\n api \"g:a:$b\"\n";
            format!("dependencies {{ {} }}\n", nest(each, "}", n))
        }),
        ("reached", &|n| {
            let one = "project(':a').configurations.a(";
            format!("dependencies.add(b, c)\n{}\n", nest(one, ")", n))
        }),
        ("blocks", &|n| {
            let one = "project(':a').configurations { ";
            format!("dependencies.add(b, c)\n{}\n", nest(one, "}", n))
        }),
        ("signs", &|n| {
            format!("dependencies {{ {} }}\n", "+a - b; ".repeat(n))
        }),
    ];
    for (what, make) in forms {
        let (one, two) = (steps(&make(1000)), steps(&make(2000)));
        assert!(two <= one * 5 / 2, "{what}: {one} {two}");
    }
}

/// A name that the script gives to a configuration is one wherever it is
/// called; another name is not.
#[test]
fn a_configuration_of_the_script_is_known_by_its_name() {
    let run = |file: &str, s: &str| noted(file, &format!("{s}\nx.left(libs.a)\n"), &[]);
    for s in [
        "configurations { left }",
        "configurations { left; right }",
        "configurations { left { transitive = false } }",
        "configurations {\n    left\n    right\n}",
        "configurations { create('left') }",
        "configurations.create('left')",
        "configurations.register('left') { }",
    ] {
        assert!(run("build.gradle", s), "{s}");
    }
    for s in [
        "create('left')",
        "x.create('left')",
        "configurations { left.extendsFrom api }",
        "configurations.named('left')",
        "left",
    ] {
        assert!(!run("build.gradle", s), "{s}");
    }
    let s = "configurations { all { } }\nx.all(libs.a)\n";
    assert!(!noted("build.gradle", s, &[]));
    for s in [
        "val left by configurations.creating",
        "configurations { val left by creating }",
    ] {
        assert!(run("build.gradle.kts", s), "{s}");
    }
    for s in ["val left by lazy { x }", "configurations { left }"] {
        assert!(!run("build.gradle.kts", s), "{s}");
    }
}

/// A row is made with the value that a variable has, so one whose value can
/// be another at that place is noted, when the name of the package hangs on
/// it.
#[test]
fn a_package_named_by_a_variable_that_changes_is_noted() {
    let run = |before: &str, api: &str| {
        let s = format!("{before}\ndependencies {{\n    {api}\n}}\n");
        noted("build.gradle", &s, &[])
    };
    let name = "api \"g:$n:1\"";
    for s in [
        "def n = 'a'\nn = 'b'",
        "def n = 'a'; n = 'b'",
        "def n = 'a'\nn += 'b'",
        "def n = 'a'\nif (x) { n = 'b' }",
        "def n = 'a'\next.n = 'b'",
        "def n = 'a'\nn = f('a')",
        "def n = 'a'\nn = 'a' + x",
        "def n = 'a'\nn.x = 'b'",
        "def n = 'a'\ndef (m, n) = ['a', 'b']",
        "def n = 'a'\nxs.each { n -> y }",
        "def n = 'a'\nxs.each { m, n -> y }",
        "def n = 'a'\nfor (n in xs) { y }",
        "def n = 'a'\ndef f(n) { y }",
        "def n = 'a'\nString f(m, n) { y }",
        "def n = 'a'\nif (x) { catch (n) { } }",
        // It is not known outside of its block.
        "if (x) { def n = 'a' }",
    ] {
        assert!(run(s, name), "{s}");
    }
    for s in [
        "def n = 'a'",
        "def n = 'a'\nn = 'a'",
        "def n = 'a'; def m = 'b'; m = 'c'",
        "def n = 'a'\nif (n == 'b') { }",
        "def n = 'a'\nif (n != 'b' || n <= 'c') { }",
        "def n = 'a'\nxs.each { m -> f(n) }",
        "def n = 'a'\nxs.each { f(n) - y }",
        "def n = 'a'\nString f(m) { n }",
        "def n = 'a'\nString f = g(n) + 'x'",
        "def n = 'a'\nfor (m in [n]) { y }",
        "def n = 'a'\nf(n) { y }",
    ] {
        assert!(!run(s, name), "{s}");
    }
    let changes = "def n = 'a'\nn = 'b'";
    for (api, want) in [
        ("api \"g:${n}:1\"", true),
        ("api \"g:${n.trim()}:1\"", true),
        ("api \"g:$n-x:1\"", true),
        ("api \"$n:a:1\"", true),
        ("api group: 'g', name: n, version: '1'", true),
        ("api(group: n, name: 'a')", true),
        ("api(group = n, name = 'a')", true),
        ("api group: 'g', name: \"$n\"", true),
        ("api group: 'g', name: 'a', version: n", false),
        ("api group: 'g', name: 'a', version: \"$n\"", false),
        ("api \"g:a:$n\"", false),
        ("api 'g:a:1'", false),
        ("api \"g:$m_n:1\"", false),
    ] {
        assert_eq!(run(changes, api), want, "{api}");
    }
}

/// An `import` ends at a `;`.
#[test]
fn code_after_an_import_on_its_line_is_read() {
    let s = "import a.B; dependencies.add('api', 'g:a:1')\n";
    assert!(noted("build.gradle", s, &[]));
    let s = "import org.x.dependencies.DependencyHandler\nimport a.fromDependencyCollector\n";
    assert!(!noted("build.gradle", s, &[]));
}

/// What a closure says of the version is kept with it, as a catalog's is, and
/// so is what an enforced platform does.
#[test]
fn gradle_closures_and_enforced_platforms_keep_their_version_rules() {
    for (file, open, close) in [("build.gradle.kts", "(", ")"), ("build.gradle", " ", "")] {
        let line =
            |notation: &str, closure: &str| format!("  implementation(\"{notation}\"){closure}\n");
        let call = |name: &str, v: &str| format!("{name}{open}\"{v}\"{close}");
        let version = |body: String| format!(" {{ version {{ {body} }} }}");
        let force = if file.ends_with("kts") {
            "isForce"
        } else {
            "force"
        };
        let text = [
            "plugins { id(\"java-library\") }\ndependencies {\n".to_string(),
            line("g:plain:1.5", ""),
            line("g:excl:1.5", " { exclude(group = \"x\") }"),
            line("g:strict", &version(call("strictly", "1.5"))),
            line("g:over:1.4", &version(call("strictly", "1.5"))),
            line("g:reject:1.5", &version(call("reject", "1.6"))),
            line(
                "g:both:1.4",
                &version(format!(
                    "{}; {}",
                    call("reject", "1.6"),
                    call("strictly", "1.5")
                )),
            ),
            line("g:require", &version(call("require", "1.5"))),
            line("g:prefer", &version(call("prefer", "1.5"))),
            line(
                "g:computed:1.5",
                &version(format!("strictly{open}v{close}")),
            ),
            line("g:force:1.5", &format!(" {{ {force} = true }}")),
            line("g:noforce:1.5", &format!(" {{ {force} = false }}")),
            "  implementation(platform(\"g:bom:1.5\"))\n".into(),
            "  implementation(enforcedPlatform(\"g:enforced:1.5\"))\n}\n".into(),
        ]
        .concat();
        let out = run(&[(file, text.as_str())]);
        for (name, want) in [
            ("plain", "1.5"),
            ("excl", "1.5"),
            ("strict", "strictly=1.5"),
            ("over", "strictly=1.5"),
            ("reject", "require=1.5;reject=1.6"),
            // A strict version takes back what was rejected before it.
            ("both", "strictly=1.5"),
            ("require", "1.5"),
            ("prefer", "prefer=1.5"),
            ("computed", "strictly=?"),
            ("force", "force=1.5"),
            ("noforce", "1.5"),
            ("bom", "1.5"),
            ("enforced", "force=1.5"),
        ] {
            let d = one(&out, file, &format!("g:{name}"));
            assert_eq!(raw(d), Some(want), "{file} {name}");
        }
    }
}

/// The rules of a closure count in their order, and one under a condition may
/// count or not. By Gradle 8.14.3.
#[test]
fn the_rules_of_a_closure_count_in_their_order() {
    for (closure, want) in [
        ("prefer '1.4'; strictly '1.5'", "strictly=1.5;prefer=1.4"),
        ("strictly '1.5'; prefer '1.4'", "strictly=1.5;prefer=1.4"),
        ("strictly '1.5'; reject '1.6'", "strictly=1.5;reject=1.6"),
        ("reject '1.6'; prefer '1.5'", "require=1.3;prefer=1.5"),
        ("strictly '1.5'; require '1.6'", "1.6"),
        ("require '1.6'; strictly '1.5'", "strictly=1.5"),
        ("if (x) { strictly '1.5' }", "1.3 | strictly=1.5"),
        ("if (x) strictly '1.5'", "1.3 | strictly=1.5"),
        (
            "if (x)\n strictly '1.5'\n prefer '1.4'",
            "require=1.3;prefer=1.4 | strictly=1.5;prefer=1.4",
        ),
        (
            "if (x) { strictly '1.5' } else { require '1.6' }",
            "1.3 | 1.6 | strictly=1.5",
        ),
        ("if (x) { require '1.3' }", "1.3"),
        ("if (x) { reject '1.6' }", "1.3 | require=1.3;reject=1.6"),
        ("if (x) { return }\n strictly '1.5'", "1.3 | strictly=1.5"),
        ("if (x) return\n strictly '1.5'", "1.3 | strictly=1.5"),
        ("x.each { strictly '1.5' }", "1.3 | strictly=1.5"),
        ("x && strictly('1.5')", "1.3 | strictly=1.5"),
        ("strictly '1.5'\n if (x) { println(x) }", "strictly=1.5"),
        // The end of the line ends the value, and an operator does not.
        ("strictly '1.5'\n because 'x'", "strictly=1.5"),
        ("strictly('1.5'\n + x)", "strictly=?"),
        ("strictly '1.5' as String", "strictly=?"),
        ("strictly('1.' + '5')", "strictly=?"),
        (
            "if (a) prefer '1'; if (b) prefer '2'; if (c) prefer '3'; if (d) prefer '4'; \
             if (e) prefer '5'; if (f) prefer '6'; if (g) prefer '7'; if (h) prefer '8'",
            "strictly=?",
        ),
    ] {
        let text = format!(
            "plugins {{ id 'java-library' }}\ndependencies {{\n  \
             implementation('g:a:1.3') {{\n version {{\n {closure}\n }}\n }}\n}}\n"
        );
        let out = run(&[("build.gradle", text.as_str())]);
        assert_eq!(
            raw(one(&out, "build.gradle", "g:a")),
            Some(want),
            "{closure}"
        );
    }
}

/// `libs.versions.x.get()` is a text, whatever the catalog says beside it,
/// and `!!` is a part of the version outside a notation.
#[test]
fn a_catalog_version_in_a_notation_is_a_minimum() {
    let toml = "[versions]\nstrict = { strictly = \"1.5\", prefer = \"1.4\" }\n\
                bangs = \"1.5!!\"\nlisted = { require = \"1.5\", reject = [\"1.6\"] }\n\
                prefer = { prefer = \"1.5\" }\nplain = \"1.5\"\n\
                none = { require = \"1.5\", rejectAll = true }\n";
    for (alias, want) in [
        ("strict", "1.5"),
        ("bangs", "1.5"),
        ("listed", "1.5"),
        ("prefer", "1.5"),
        ("plain", "1.5"),
        ("none", "${libs.versions.none.get()}"),
    ] {
        let text = format!(
            "plugins {{ id 'java-library' }}\ndependencies {{\n  \
             implementation \"g:a:${{libs.versions.{alias}.get()}}\"\n}}\n"
        );
        let out = run(&[
            ("gradle/libs.versions.toml", toml),
            ("build.gradle", text.as_str()),
        ]);
        let d = one(&out, "build.gradle", "g:a");
        assert_eq!(raw(d), Some(want), "{alias}");
    }
    let text = "dependencies {\n  implementation group: 'g', name: 'a', version: '1.5!!'\n}\n";
    let out = run(&[("build.gradle", text)]);
    assert_eq!(raw(one(&out, "build.gradle", "g:a")), Some("require=1.5!!"));
}

/// What is said of `g:a` in one classpath after the other: what always holds,
/// and after a `?` what may.
fn said(files: &[(&str, &str)], manifest: &str) -> Vec<String> {
    let out = run(files);
    let m = module(&out, manifest);
    let ways = out.together.iter().find(|t| t.0 == m && t.1 == "g:a");
    let text =
        |w: &crate::version::Together| format!("{} ? {}", w.all.join(" & "), w.maybe.join(" & "));
    ways.map(|t| t.2.iter().map(text).collect())
        .unwrap_or_default()
}

/// Everything a script says of a package is kept, for each classpath.
#[test]
fn a_script_says_more_of_a_package_than_its_rows() {
    let all_conf = |rule: &str| {
        format!("  implementation 'g:a:1.4'\n}}\nconfigurations.all {{\n  {rule}\n}}\nif (y) {{")
    };
    let many: String = (0..40)
        .map(|i| format!("  implementation 'g:a:1.{i}'\n"))
        .collect();
    let cases: Vec<(String, &[&str])> = vec![
        // The rows alone say as much.
        ("  implementation 'g:a:1.4'".into(), &[]),
        ("  implementation 'g:a'".into(), &[]),
        ("  implementation 'g:a:1.4'\n  testImplementation 'g:a:1.4'".into(), &[]),
        ("  implementation 'g:a:1.4'\n  constraints { implementation 'g:b:1.5' }".into(), &[]),
        (
            "  implementation 'g:a:1.4'\n  constraints { implementation('g:a') { version { strictly '1.5' } } }".into(),
            &["1.4 & strictly=1.5 ? "],
        ),
        (
            "  implementation 'g:a'\n  constraints { implementation 'g:a:1.5!!' }".into(),
            &["1.5!! ? "],
        ),
        // An enforced platform is as strict, and yields to what is forced.
        (
            "  implementation enforcedPlatform('g:a:1.5')\n  api 'g:a:1.7'".into(),
            &["1.7 & strictly=1.5 ? "],
        ),
        (
            "  implementation enforcedPlatform('g:a:1.5')\n}\nconfigurations.all {\n  \
             resolutionStrategy.force 'g:a:1.4'\n}\nif (y) {"
                .into(),
            &["force=1.4 & strictly=1.5 ? "],
        ),
        (
            "  implementation 'g:a:1.4'\n  api 'g:a:1.5!!'".into(),
            &["1.4 & 1.5!! ? "],
        ),
        // The tests have both, and the project itself has one.
        (
            "  implementation 'g:a:1.4'\n  testImplementation 'g:a:1.7'".into(),
            &["1.4 ? ", "1.4 & 1.7 ? "],
        ),
        (
            "  compileOnly 'g:a:1.4'\n  runtimeOnly 'g:a:1.7'".into(),
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "  api 'g:a'\n  constraints { testImplementation 'g:a:1.4' }".into(),
            &[" ? ", "1.4 ? "],
        ),
        // Nothing says what is a part of a configuration of the build's own.
        (
            "  implementation 'g:a:1.4'\n  custom 'g:a:1.7'".into(),
            &["1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        // One that the script makes is a part of what it says.
        (
            "  implementation 'g:a:1.4'\n  own 'g:a:1.7'\n}\nconfigurations { own }\nif (y) {".into(),
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "  implementation 'g:a:1.4'\n  if (x) { api 'g:a:1.7' }".into(),
            &["1.4 ? 1.7"],
        ),
        (
            "  implementation 'g:a:1.4'\n  if (x) api 'g:a:1.7'".into(),
            &["1.4 ? 1.7"],
        ),
        (
            "  if (x) { api 'g:a:1.7' } else { api 'g:a:1.4' }".into(),
            &["1.7 ? 1.4", "1.4 ? 1.7"],
        ),
        (
            "  if (x) api 'g:a:1.7'\n  else api 'g:a:1.4'".into(),
            &["1.7 ? 1.4", "1.4 ? 1.7"],
        ),
        (
            all_conf("resolutionStrategy { force 'g:a:1.5' }"),
            &["1.4 & force=1.5 ? "],
        ),
        (
            all_conf("resolutionStrategy.force('g:b:1.5', 'g:a:1.5')"),
            &["1.4 & force=1.5 ? "],
        ),
        (all_conf("resolutionStrategy.force('g:b:1.5')"), &[]),
        (
            all_conf("resolutionStrategy.force(pinned)"),
            &["1.4 ? force=?"],
        ),
        (
            all_conf("resolutionStrategy.eachDependency { useVersion '1.5' }"),
            &["1.4 & force=1.5 ? "],
        ),
        (
            all_conf("resolutionStrategy.eachDependency { useVersion pinned }"),
            &["1.4 & force=? ? "],
        ),
        (
            all_conf("if (x) { resolutionStrategy.force 'g:a:1.5' }"),
            &["1.4 ? force=1.5"],
        ),
        (
            "  implementation 'g:a:1.4'\n}\nconfigurations.compileClasspath {\n  \
             resolutionStrategy.force 'g:a:1.5'\n}\nif (y) {".into(),
            &["1.4 & force=1.5 ? ", "1.4 ? "],
        ),
        (many, &[" ? force=?"]),
        (
            format!("  implementation 'g:a:1.4'\n  api 'g:a:{}'", "1.".repeat(2000)),
            &[" ? force=?"],
        ),
    ];
    for (body, want) in &cases {
        let text = format!("plugins {{ id 'java-library' }}\ndependencies {{\n{body}\n}}\n");
        assert_eq!(
            &said(&[("build.gradle", &text)], "build.gradle")[..],
            *want,
            "{body}"
        );
    }
    // The build script has a classpath of its own.
    let text = "buildscript {\n  dependencies { classpath 'g:a:1.7' }\n}\n\
                dependencies {\n  implementation 'g:a:1.4'\n}\n";
    let got = said(&[("build.gradle", text)], "build.gradle");
    assert_eq!(got, ["1.7 ? ", "1.4 ? "]);
}

/// The root script and the scripts applied by path have a say too.
#[test]
fn other_scripts_of_the_build_say_something_of_a_package() {
    let app = "apply from: '../pins.gradle'\ndependencies {\n  implementation 'g:a:1.4'\n}\n";
    let pins = "dependencies {\n  constraints { implementation 'g:a:1.5!!' }\n}\n";
    let settings = "include 'app'\n";
    let root = |block: &str| {
        format!(
            "{block} {{\n  configurations.all {{ resolutionStrategy.force 'g:a:1.6' }}\n  \
                 dependencies {{ constraints {{ implementation 'g:a:1.3' }} }}\n}}\n"
        )
    };
    for (block, want) in [
        ("subprojects", "1.3 & 1.4 & 1.5!! & force=1.6 ? "),
        ("allprojects", "1.3 & 1.4 & 1.5!! & force=1.6 ? "),
        ("println", "1.4 & 1.5!! ? "),
    ] {
        let root = root(block);
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", root.as_str()),
            ("pins.gradle", pins),
            ("app/build.gradle", app),
        ];
        assert_eq!(said(&files, "app/build.gradle"), [want], "{block}");
    }
}

/// A catalog names what it rejects in a list, or rejects everything.
#[test]
fn a_catalog_keeps_what_it_rejects() {
    let cases = [
        (
            r#"{ require = "1.5", reject = ["1.7"] }"#,
            "require=1.5;reject=1.7",
        ),
        (
            r#"{ strictly = "[1,2)", prefer = "1.5", reject = ["1.7", "1.8"] }"#,
            "strictly=[1,2);prefer=1.5;reject=1.7,1.8",
        ),
        (
            r#"{ strictly = "1.5", rejectAll = true }"#,
            "strictly=1.5;reject=+",
        ),
        (
            r#"{ require = "1.5", rejectAll = true }"#,
            "require=1.5;reject=+",
        ),
        (r#"{ require = "1.5", rejectAll = false }"#, "1.5"),
        // No boolean: not taken for a false one.
        (
            r#"{ require = "1.5", rejectAll = "false" }"#,
            "require=1.5;reject=+",
        ),
        (r#"{ require = "1.5", reject = [] }"#, "1.5"),
        (
            r#"{ require = "1.5", reject = [17] }"#,
            "require=1.5;reject=?",
        ),
        (
            r#"{ require = "1.5", reject = "1.7" }"#,
            "require=1.5;reject=1.7",
        ),
    ];
    let long = format!(
        "{{ require = \"1.5\", reject = [{}] }}",
        "\"1.7\",".repeat(200)
    );
    let long = (long.as_str(), "require=1.5;reject=?");
    for (version, want) in cases.into_iter().chain([long]) {
        let toml = format!(
            "[versions]\nv = {version}\n[libraries]\n\
             own = {{ module = \"g:own\", version = {version} }}\n\
             shared = {{ module = \"g:shared\", version.ref = \"v\" }}\n"
        );
        let out = run(&[
            ("gradle/libs.versions.toml", toml.as_str()),
            (
                "build.gradle.kts",
                "plugins { id(\"java-library\") }\ndependencies {\n  \
                 implementation(libs.own)\n  implementation(libs.shared)\n}\n",
            ),
        ]);
        for name in ["g:own", "g:shared"] {
            let d = one(&out, "build.gradle.kts", name);
            assert_eq!(raw(d), Some(want), "{name} {version}");
        }
    }
}

/// A closure of `platform(...)` and the like says as much of the version as
/// one of the configuration does.
#[test]
fn a_closure_inside_the_notation_counts() {
    let strict = "{ version { strictly(\"1.5\") } }";
    for (notation, want) in [
        (format!("platform(\"g:a:1.5\") {strict}"), "strictly=1.5"),
        (format!("platform(\"g:a:1.4\") {strict}"), "strictly=1.5"),
        (format!("platform(\"g:a\") {strict}"), "strictly=1.5"),
        (format!("platform(libs.a) {strict}"), "strictly=1.5"),
        (
            format!("testFixtures(\"g:a:1.5\") {strict}"),
            "strictly=1.5",
        ),
        (
            format!("enforcedPlatform(\"g:a:1.4\") {strict}"),
            "strictly=1.5",
        ),
        (
            "platform(\"g:a:1.5\") { version { reject(\"1.7\") } }".into(),
            "require=1.5;reject=1.7",
        ),
        (
            "platform(\"g:a:1.5\") { version { rejectAll() } }".into(),
            "require=1.5;reject=+",
        ),
        // The closure runs after the version was made strict.
        (
            "enforcedPlatform(\"g:a:1.5\") { version { require(\"1.6\") } }".into(),
            "1.6",
        ),
        (
            "enforcedPlatform(\"g:a:1.5\") { version { reject(\"1.7\") } }".into(),
            "force=1.5;reject=1.7",
        ),
        (
            "enforcedPlatform(\"g:a:1.5\") { exclude(group = \"x\") }".into(),
            "force=1.5",
        ),
        ("platform(\"g:a:1.5\") { because(\"x\") }".into(), "1.5"),
    ] {
        for (file, line) in [
            ("build.gradle.kts", format!("implementation({notation})")),
            ("build.gradle", format!("implementation({notation})")),
            ("build.gradle", format!("implementation {notation}")),
        ] {
            let text =
                format!("plugins {{ id(\"java-library\") }}\ndependencies {{\n  {line}\n}}\n");
            let out = run(&[
                (
                    "gradle/libs.versions.toml",
                    "[libraries]\na = { module = \"g:a\", version = \"1.4\" }\n",
                ),
                (file, text.as_str()),
            ]);
            assert_eq!(raw(one(&out, file, "g:a")), Some(want), "{file} {line}");
        }
    }
}

/// Only what is written out is taken: a value that is computed is not known.
#[test]
fn a_computed_part_of_a_version_rule_is_not_known() {
    for (closure, want) in [
        ("isForce = true", "force=1.5"),
        ("isForce = false", "1.5"),
        ("isForce = pinned", "force=?"),
        ("isForce = !pinned", "force=?"),
        ("isForce = true && pinned", "force=?"),
        ("isForce = false || pinned", "force=?"),
        ("isForce = true\n    because(\"x\")", "force=1.5"),
        ("version { strictly(\"$v\") }", "strictly=?"),
        ("version { strictly(\"1.${minor}\") }", "strictly=?"),
        ("version { strictly(\"1.\" + minor) }", "strictly=?"),
        ("version { strictly(\"1.5\".trim()) }", "strictly=?"),
        ("version { rejectAll() }", "require=1.5;reject=+"),
        ("version { rejectAll(x) }", "require=1.5;reject=?"),
        ("version { reject(\"1.6\", x) }", "require=1.5;reject=?"),
        ("version { reject(\"1.6\" + x) }", "require=1.5;reject=?"),
        (
            "version { reject(\"1.6\", \"1.7\") }",
            "require=1.5;reject=1.6,1.7",
        ),
    ] {
        let text = format!(
            "plugins {{ id(\"java-library\") }}\ndependencies {{\n  \
             implementation(\"g:a:1.5\") {{ {closure} }}\n}}\n"
        );
        let out = run(&[("build.gradle.kts", text.as_str())]);
        let d = one(&out, "build.gradle.kts", "g:a");
        assert_eq!(raw(d), Some(want), "{closure}");
    }
}

/// What is said of `g:a` in `app`, whose script and those of the root and of
/// `gradle/pins` are given.
fn said_in_app(ext: &str, root: &str, pins: &str, app: &str) -> Vec<String> {
    let settings = format!("settings{ext}");
    let (root_file, pins_file, app_file) = (
        format!("build{ext}"),
        format!("gradle/pins{ext}"),
        format!("app/build{ext}"),
    );
    let files = [
        (settings.as_str(), "include(\"app\", \"lib\")\n"),
        (root_file.as_str(), root),
        (pins_file.as_str(), pins),
        (app_file.as_str(), app),
        (
            "lib/build.gradle",
            "dependencies { implementation 'g:a:1.4' }\n",
        ),
    ];
    said(&files, &app_file)
}

const APP_ROW: &str = "dependencies {\n  implementation(\"g:a:1.4\")\n}\n";
const FORCE_5: &str = "configurations.all { resolutionStrategy.force(\"g:a:1.5\") }\n";

/// A script that is applied by a path is read wherever the path can be known,
/// relative to the project that applies it; else anything may hold. By Gradle
/// 8.14 and 9.2.
#[test]
fn a_script_applied_by_any_known_path_is_read() {
    let forced = vec!["1.4 & force=1.5 ? ".to_string()];
    let open = vec!["1.4 ? force=?".to_string()];
    for (from, known) in [
        ("\"$rootDir/gradle/pins.EXT\"", true),
        ("\"${rootDir}/gradle/pins.EXT\"", true),
        ("\"${rootDir.path}/gradle/pins.EXT\"", true),
        ("\"${project.rootDir}/gradle/pins.EXT\"", true),
        ("\"${rootProject.projectDir}/gradle/pins.EXT\"", true),
        ("\"${rootProject.rootDir}/app/../gradle/pins.EXT\"", true),
        ("\"$projectDir/../gradle/pins.EXT\"", true),
        ("\"${project.projectDir}/../gradle/pins.EXT\"", true),
        ("\"../gradle/pins.EXT\"", true),
        ("\"../gradle/$name.EXT\"", true),
        ("rootProject.file(\"gradle/pins.EXT\")", true),
        ("file(\"../gradle/pins.EXT\")", true),
        ("file(\"$rootDir/gradle/pins.EXT\")", true),
        ("project.file(\"../gradle/pins.EXT\")", true),
        ("rootDir.path + \"/gradle/pins.EXT\"", true),
        ("\"$rootDir\" + \"/gradle/\" + \"pins.EXT\"", true),
        ("rootDir.resolve(\"gradle/pins.EXT\")", true),
        ("new File(rootDir, \"gradle/pins.EXT\")", true),
        ("File(rootDir, \"gradle/pins.EXT\")", true),
        ("rootProject.file(\"gradle/pins.EXT\").path", true),
        // Another place, and what only a build knows.
        ("\"gradle/pins.EXT\"", false),
        ("file(\"gradle/pins.EXT\")", false),
        ("rootProject.file(\"pins.EXT\")", false),
        ("\"$rootDir/gradle/$other.EXT\"", false),
        ("\"https://example.com/gradle/pins.EXT\"", false),
        ("\"/gradle/pins.EXT\"", false),
        ("\"$home/gradle/pins.EXT\"", false),
        ("file(\"/../gradle/pins.EXT\")", false),
        ("rootProject.file(\"/gradle/pins.EXT\")", false),
        ("tools.file(\"../gradle/pins.EXT\")", false),
        ("find(\"../gradle/pins.EXT\")", false),
        ("\"../../gradle/pins.EXT\"", false),
    ] {
        for ext in [".gradle", ".gradle.kts"] {
            let from = from.replace("EXT", &ext[1..]);
            let (apply, block) = if ext.ends_with("kts") {
                (
                    format!("apply(from = {from})"),
                    format!("apply {{ from({from}) }}"),
                )
            } else {
                (
                    format!("apply from: {from}"),
                    format!("apply {{ from {from} }}"),
                )
            };
            for apply in [apply, block] {
                let name = if ext.ends_with("kts") { "val" } else { "def" };
                let app = format!("{name} name = \"pins\"\n{apply}\n{APP_ROW}");
                let want = if known { &forced } else { &open };
                assert_eq!(&said_in_app(ext, "", FORCE_5, &app), want, "{apply}");
            }
        }
    }
}

/// Scripts that apply scripts, and those that the root applies to a project.
#[test]
fn applied_scripts_are_followed_from_one_to_the_next() {
    let read = |files: &[(&str, &str)]| {
        let mut all = vec![("settings.gradle", "include 'app', 'lib'\n")];
        all.extend_from_slice(files);
        said(&all, "app/build.gradle")
    };
    let app = |more: &str| format!("{more}\n{APP_ROW}");
    let deep = "apply from: 'deep.gradle'\n";
    // From the second script on too a path starts at the project.
    let nested = app("apply from: \"$rootDir/gradle/pins.gradle\"");
    for (path, want) in [
        ("app/deep.gradle", "1.4 & force=1.5 ? "),
        ("gradle/deep.gradle", "1.4 ? force=?"),
    ] {
        let files = [
            ("app/build.gradle", nested.as_str()),
            ("gradle/pins.gradle", deep),
            (path, FORCE_5),
        ];
        assert_eq!(read(&files), [want], "{path}");
    }
    // Under a condition each of them is.
    for (first, second, want) in [
        ("", "", "1.4 & force=1.5 ? "),
        ("if (x) ", "", "1.4 ? force=1.5"),
        ("", "if (x) ", "1.4 ? force=1.5"),
    ] {
        let app = app(&format!(
            "{first}apply from: \"$rootDir/gradle/pins.gradle\""
        ));
        let pins = format!("{second}apply from: \"$rootDir/gradle/deep.gradle\"\n");
        let files = [
            ("app/build.gradle", app.as_str()),
            ("gradle/pins.gradle", pins.as_str()),
            ("gradle/deep.gradle", FORCE_5),
        ];
        assert_eq!(read(&files), [want], "{first} {second}");
    }
    let maybe = app("if (x) { apply from: \"$rootDir/gradle/pins.gradle\" }");
    for pins in [
        "dependencies { constraints { api 'g:a:1.7' } }",
        "dependencies { api 'g:a:1.7' }",
    ] {
        let files = [
            ("app/build.gradle", maybe.as_str()),
            ("gradle/pins.gradle", pins),
        ];
        assert_eq!(read(&files), ["1.4 ? 1.7"], "{pins}");
    }
    // Two that apply each other.
    let round = [
        ("app/build.gradle", nested.as_str()),
        (
            "gradle/pins.gradle",
            "apply from: \"$rootDir/gradle/b.gradle\"\n",
        ),
        (
            "gradle/b.gradle",
            "apply from: \"$rootDir/gradle/pins.gradle\"\ndependencies { constraints { api 'g:a:1.6' } }\n",
        ),
    ];
    assert_eq!(read(&round), ["1.4 & 1.6 ? "]);
    let plain = app("");
    for (root, want) in [
        (
            "subprojects { apply from: \"$rootDir/gradle/pins.gradle\" }",
            "1.4 & force=1.5 ? ",
        ),
        (
            "subprojects { apply from: '../gradle/pins.gradle' }",
            "1.4 & force=1.5 ? ",
        ),
        (
            "allprojects { apply from: rootProject.file('gradle/pins.gradle') }",
            "1.4 & force=1.5 ? ",
        ),
        (
            "project(':app') { apply from: \"$rootDir/gradle/pins.gradle\" }",
            "1.4 & force=1.5 ? ",
        ),
        (
            "subprojects { if (x) { apply from: \"$rootDir/gradle/pins.gradle\" } }",
            "1.4 ? force=1.5",
        ),
        (
            "subprojects { if (x) apply from: \"$rootDir/gradle/pins.gradle\" }",
            "1.4 ? force=1.5",
        ),
        (
            "subprojects { apply from: \"$rootDir/gradle/$x\" }",
            "1.4 ? force=?",
        ),
        // What the root applies to itself may still configure the others.
        ("apply from: \"$rootDir/$x\"", "1.4 ? force=?"),
    ] {
        let files = [
            ("app/build.gradle", plain.as_str()),
            ("build.gradle", root),
            ("gradle/pins.gradle", FORCE_5),
        ];
        assert_eq!(read(&files), [want], "{root}");
    }
    let same: [String; 0] = [];
    for root in [
        "project(':lib') { apply from: \"$rootDir/gradle/pins.gradle\" }",
        "project(':lib') { apply from: \"$rootDir/$x\" }",
        "apply from: \"$rootDir/gradle/pins.gradle\"",
    ] {
        let files = [
            ("app/build.gradle", plain.as_str()),
            ("build.gradle", root),
            ("gradle/pins.gradle", FORCE_5),
        ];
        assert_eq!(read(&files), same, "{root}");
    }
    // A block for other projects, in a script that the root applies.
    let files = [
        ("app/build.gradle", plain.as_str()),
        ("build.gradle", "apply from: 'gradle/pins.gradle'"),
        (
            "gradle/pins.gradle",
            "subprojects { configurations.all { resolutionStrategy.force 'g:a:1.6' } }",
        ),
    ];
    assert_eq!(read(&files), ["1.4 & force=1.6 ? "]);
    // One in an applied script is read once more by the script that applies it.
    let twice = app("if (x) { apply from: \"$rootDir/gradle/pins.gradle\" }\n\
         apply from: \"$rootDir/gradle/pins.gradle\"");
    let files = [
        ("app/build.gradle", twice.as_str()),
        ("gradle/pins.gradle", FORCE_5),
    ];
    assert_eq!(read(&files), ["1.4 & force=1.5 ? "]);
}

/// Which projects a block of another project's script is for.
#[test]
fn a_block_for_other_projects_reaches_those_it_names() {
    const YES: &str = "1.4 & force=1.5 ? ";
    const MAYBE: &str = "1.4 ? force=1.5";
    for (block, want) in [
        ("subprojects", Some(YES)),
        ("allprojects", Some(YES)),
        ("rootProject.subprojects", Some(YES)),
        ("project(\":app\")", Some(YES)),
        ("project(\"app\")", Some(YES)),
        ("project(\":lib\")", None),
        ("project(\":$x\")", Some(MAYBE)),
        ("configure(subprojects)", Some(YES)),
        ("configure(project(\":app\"))", Some(YES)),
        (
            "configure(listOf(project(\":app\"), project(\":lib\")))",
            Some(YES),
        ),
        ("configure([project(\":lib\")])", None),
        (
            "configure(subprojects.filter { it.name != \"lib\" })",
            Some(YES),
        ),
        ("configure(subprojects.filter { it.name != \"app\" })", None),
        ("configure(subprojects.filter { it.name == \"lib\" })", None),
        (
            "configure(subprojects.filter { it.name == x })",
            Some(MAYBE),
        ),
        (
            "configure(subprojects.filter { it.name != x })",
            Some(MAYBE),
        ),
        (
            "configure(subprojects.filter { it.name != \"app\" || y })",
            Some(MAYBE),
        ),
        ("configure(subprojects - project(\":app\"))", None),
        ("configure(subprojects - project(y))", Some(MAYBE)),
        ("configure(javaProjects)", Some(MAYBE)),
        // The closure of `each` leaves the names in it to the script.
        ("subprojects.each", None),
        ("gradle.beforeProject", None),
        ("gradle.allprojects", Some(YES)),
        ("println", None),
    ] {
        let root = format!("{block} {{ {FORCE_5} }}\n");
        let got = said_in_app(".gradle", &root, "", APP_ROW);
        let want: Vec<&str> = want.into_iter().collect();
        assert_eq!(got, want, "{block}");
    }
    // Of settings, and of a project between the root and this one.
    let deep = |settings: &str, middle: &str| {
        let settings = format!("include 'mid', 'mid:app'\n{settings}");
        let files = [
            ("settings.gradle", settings.as_str()),
            ("build.gradle", ""),
            ("mid/build.gradle", middle),
            ("mid/app/build.gradle", APP_ROW),
        ];
        said(&files, "mid/app/build.gradle")
    };
    let none: [&str; 0] = [];
    let of = |block: &str| format!("{block} {{ {FORCE_5} }}");
    assert_eq!(deep(&of("gradle.allprojects"), ""), [YES]);
    // Settings have no project of their own.
    assert_eq!(deep(&of("gradle.beforeProject"), ""), [MAYBE]);
    assert_eq!(deep(&of("pluginManagement"), ""), [MAYBE]);
    assert_eq!(deep("", &of("subprojects")), [YES]);
    assert_eq!(deep("", &of("project(':mid:app')")), [YES]);
    assert_eq!(deep("", &of("project('app')")), [YES]);
    assert_eq!(deep("", &of("project(':app')")), none);
    assert_eq!(deep("", FORCE_5), none);
    // A closure of a dependency on a project configures none.
    let closure = "dependencies { implementation(project(':app')) { force 'g:a:1.5' } }";
    assert_eq!(said_in_app(".gradle", closure, "", APP_ROW), none);
}

/// Each value that a variable can have counts, and one that is replaced before
/// anything reads it does not. By Gradle 8.14 and 9.2.
#[test]
fn a_variable_has_each_value_that_it_can_have() {
    let cases = [
        // Groovy.
        (".gradle", "def v = '1.4'", "1.4"),
        (".gradle", "def v = '1.4'\nif (x) v = '1.7'", "1.4 | 1.7"),
        (
            ".gradle",
            "def v = '1.4'\nif (x) { v = '1.7' }",
            "1.4 | 1.7",
        ),
        (".gradle", "String v = '1.4'\nif (x) v = '1.7'", "1.4 | 1.7"),
        (
            ".gradle",
            "def v = '1.4'\n[1].each { v = '1.7' }",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "def v = '1.4'\nfor (i in [1]) { v = '1.7' }",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "def v = '1.4'\nfor (i in x) v = '1.7'",
            "1.4 | 1.7",
        ),
        (".gradle", "def v = '1.4'\nwhile (x) v = '1.7'", "1.4 | 1.7"),
        (
            ".gradle",
            "def v = '1.4'\nafterEvaluate { v = '1.7' }",
            "1.4 | 1.7",
        ),
        (".gradle", "def v = '1.4'\nv = '1.7'", "1.7"),
        (
            ".gradle",
            "def v = '1.4'\nprintln v\nv = '1.7'",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "def v = '1.4'\nprintln \"$v\"\nv = '1.7'",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "def v = '1.4'\nif (x) v = '1.6'\nv = '1.7'",
            "1.7",
        ),
        (".gradle", "def v = '1.4'\nif (x) v = '1.4'", "1.4"),
        (".gradle", "def v = x ? '1.4' : '1.7'", "1.4 | 1.7"),
        (".gradle", "def v = '1.4'\nif (x) v += '1'", "$v"),
        (".gradle", "def v = '1.4'\nif (x) v = y", "$v"),
        (".gradle", "def v = x ?: '1.4'", "$v"),
        (".gradle", "def (v, w) = ['1.4', '1.7']", "$v"),
        (".gradle", "ext.v = '1.4'", "1.4"),
        (
            ".gradle",
            "ext.v = '1.4'\nif (x) ext.v = '1.7'",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext.v = '1.4'\nif (x) project.ext.v = '1.7'",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext['v'] = '1.4'\nif (x) ext['v'] = '1.7'",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext.set('v', '1.4')\nif (x) ext.set('v', '1.7')",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext { v = '1.4' }\nif (x) setProperty('v', '1.7')",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext {\n v = '1.4'\n if (x) { v = '1.7' }\n}",
            "1.4 | 1.7",
        ),
        // Another variable of the name, in a block that has nothing to do
        // with versions.
        (
            ".gradle",
            "def v = '1.4'\ntasks.register('t') { def v = '1.7'; v = '1.8' }",
            "1.4",
        ),
        (".gradle", "def v = '1.4'\ndef f(v) { v = '1.7' }", "1.4"),
        (
            ".gradle",
            "def v = '1.4'\ntasks.each { v -> v = '1.7' }",
            "1.4",
        ),
        (".gradle", "def v = '1.4'\nprintln(v: '1.7')", "1.4"),
        (".gradle", "def v = '1.4'\nif (v == '1.7') { }", "1.4"),
        (".gradle", "def v = '1.4'\nif (x) { println 'v' }", "1.4"),
        // Kotlin.
        (".gradle.kts", "val v = \"1.4\"", "1.4"),
        (".gradle.kts", "val v: String = \"1.4\"", "1.4"),
        (
            ".gradle.kts",
            "var v = \"1.4\"\nif (x) v = \"1.7\"",
            "1.4 | 1.7",
        ),
        (
            ".gradle.kts",
            "var v = \"1.4\"\nlistOf(1).forEach { v = \"1.7\" }",
            "1.4 | 1.7",
        ),
        (
            ".gradle.kts",
            "var v = \"1.4\"\nwhen (x) { 1 -> v = \"1.7\" }",
            "1.4 | 1.7",
        ),
        (
            ".gradle.kts",
            "val v = if (x) \"1.4\" else \"1.7\"",
            "1.4 | 1.7",
        ),
        (".gradle.kts", "val v = if (x) \"1.4\" else y", "$v"),
        (".gradle.kts", "val v by extra(\"1.4\")", "1.4"),
        (".gradle.kts", "val v by extra { \"1.4\" }", "1.4"),
        (
            ".gradle.kts",
            "val v by extra(\"1.4\")\nif (x) extra[\"v\"] = \"1.7\"",
            "1.4 | 1.7",
        ),
        (
            ".gradle.kts",
            "var v = \"1.4\"\nif (x) { v = \"1.7\" }\nif (y) { v = \"1.6\" }",
            "1.4 | 1.7 | 1.6",
        ),
    ];
    for (ext, vars, want) in cases {
        let file = format!("build{ext}");
        let text = format!("{vars}\ndependencies {{\n  implementation(\"g:a:$v\")\n}}\n");
        let out = run(&[(file.as_str(), text.as_str())]);
        assert_eq!(raw(one(&out, &file, "g:a")), Some(want), "{vars}");
    }
    let many: String = (0..20).map(|i| format!("if (x) v = '1.{i}'\n")).collect();
    let text = format!("def v = '1.4'\n{many}dependencies {{ implementation \"g:a:$v\" }}\n");
    let out = run(&[("build.gradle", &text)]);
    assert_eq!(raw(one(&out, "build.gradle", "g:a")), Some("$v"));
    // Two of three values each are more ways than are followed.
    let three = |v: &str| format!("def {v} = '1'\nif (x) {v} = '2'\nif (y) {v} = '3'\n");
    let text = format!(
        "{}{}dependencies {{ implementation \"g:a:$v.$w\" }}\n",
        three("v"),
        three("w")
    );
    let out = run(&[("build.gradle", &text)]);
    assert_eq!(raw(one(&out, "build.gradle", "g:a")), Some("$v.$w"));
}

/// The entries of a map are variables too.
#[test]
fn an_entry_of_a_map_has_each_value_that_it_can_have() {
    for (ext, vars, notation, want) in [
        (
            ".gradle",
            "ext.vs = [a: '1.4', b: '1.5']",
            "\"g:a:${vs.a}\"",
            "1.4",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4', b: '1.5']",
            "\"g:a:$vs.a\"",
            "1.4",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4', b: '1.5']",
            "\"g:a:${vs['a']}\"",
            "1.4",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4', b: '1.5']",
            "\"g:a:\" + vs.a",
            "1.4",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs.a = '1.7'",
            "\"g:a:${vs.a}\"",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs['a'] = '1.7'",
            "\"g:a:${vs.a}\"",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs.put('a', '1.7')",
            "\"g:a:${vs.a}\"",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs = [a: '1.7']",
            "\"g:a:${vs.a}\"",
            "1.4 | 1.7",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs.b = '1.7'",
            "\"g:a:${vs.a}\"",
            "1.4",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs.putAll(y)",
            "\"g:a:${vs.a}\"",
            "${vs.a}",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs << [a: '1.7']",
            "\"g:a:${vs.a}\"",
            "${vs.a}",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs += [a: '1.7']",
            "\"g:a:${vs.a}\"",
            "${vs.a}",
        ),
        (
            ".gradle",
            "ext.vs = [a: '1.4']\nif (x) vs = load()",
            "\"g:a:${vs.a}\"",
            "${vs.a}",
        ),
        (
            ".gradle.kts",
            "val vs = mapOf(\"a\" to \"1.4\")\nval a = \"1.7\"",
            "\"g:a:${vs[\"a\"]}\"",
            "1.4",
        ),
    ] {
        let file = format!("build{ext}");
        let text = format!("{vars}\ndependencies {{\n  implementation({notation})\n}}\n");
        let out = run(&[(file.as_str(), text.as_str())]);
        assert_eq!(
            raw(one(&out, &file, "g:a")),
            Some(want),
            "{vars} {notation}"
        );
    }
    // One that a block among the dependencies has for itself.
    let text = "val v = \"1.4\"\ndependencies {\n  run {\n    val v = \"1.7\"\n    \
                implementation(\"g:a:$v\")\n  }\n}\n";
    let out = run(&[("build.gradle.kts", text)]);
    assert_eq!(raw(one(&out, "build.gradle.kts", "g:a")), Some("1.4 | 1.7"));
    let text = "val v = \"1.4\"\nrun {\n  val v = \"1.7\"\n  \
                dependencies { implementation(\"g:b:$v\") }\n}\n\
                dependencies { implementation(\"g:a:$v\") }\n";
    let out = run(&[("build.gradle.kts", text)]);
    assert_eq!(raw(one(&out, "build.gradle.kts", "g:a")), Some("1.4 | 1.7"));
    // A whole notation in a map, and in a sum.
    let text = "ext.libs2 = [a: 'g:a:1.4']\ndef v = '1.5'\ndependencies {\n  \
                implementation libs2.a\n  api 'g:b:' + v\n  api 'g:c:' + find()\n}\n";
    let out = run(&[("build.gradle", text)]);
    for (name, want) in [("g:a", "1.4"), ("g:b", "1.5"), ("g:c", "${?}")] {
        assert_eq!(raw(one(&out, "build.gradle", name)), Some(want), "{name}");
    }
}

/// Other scripts of the project, the root project and the property files give
/// a variable its values too.
#[test]
fn a_variable_can_come_from_another_script() {
    let row = "dependencies {\n  implementation(\"g:a:$v\")\n}\n";
    let value = |root: &str, pins: &str, app: &str, props: &str| {
        let app = format!("{app}\n{row}");
        let files = [
            ("settings.gradle", "include 'app', 'lib'\n"),
            ("gradle.properties", props),
            ("build.gradle", root),
            ("gradle/pins.gradle", pins),
            ("lib/build.gradle", "rootProject.ext.r = '1.9'\n"),
            ("app/build.gradle", app.as_str()),
        ];
        let out = run(&files);
        raw(one(&out, "app/build.gradle", "g:a")).map(str::to_string)
    };
    let apply = "apply from: \"$rootDir/gradle/pins.gradle\"";
    for (root, pins, app, props, want) in [
        ("ext.v = '1.4'", "", "", "", "1.4"),
        (
            "ext.v = '1.4'\nif (x) ext.v = '1.7'",
            "",
            "",
            "",
            "1.4 | 1.7",
        ),
        ("ext.v = '1.4'\nif (x) v = '1.7'", "", "", "", "1.4 | 1.7"),
        (
            "ext { v = '1.4' }\nif (x) { v = '1.7' }",
            "",
            "",
            "",
            "1.4 | 1.7",
        ),
        ("ext.v = '1.4'", "", "ext.v = '1.5'", "", "1.5"),
        ("ext.v = '1.4'", "", "if (x) ext.v = '1.5'", "", "1.5 | 1.4"),
        ("subprojects { ext.v = '1.4' }", "", "", "", "1.4"),
        (
            "ext.v = '1.4'\nproject(':lib') { ext.v = '1.7' }",
            "",
            "",
            "",
            "1.4",
        ),
        (
            "subprojects { ext.v = '1.4' }",
            "",
            "ext.v = '1.5'",
            "",
            "1.5 | 1.4",
        ),
        ("", "ext.v = '1.4'", apply, "", "1.4"),
        (
            "",
            "ext.v = '1.7'",
            &format!("ext.v = '1.4'\n{apply}"),
            "",
            "1.4 | 1.7",
        ),
        (
            "ext.v = '1.4'",
            "ext.v = '1.7'",
            &format!("if (x) {{ {apply} }}"),
            "",
            "1.7 | 1.4",
        ),
        (
            "",
            "ext.v = '1.7'",
            &format!("def v = '1.4'\n{apply}"),
            "",
            "1.4",
        ),
        (
            "",
            "def v = '1.7'",
            &format!("ext.v = '1.4'\n{apply}"),
            "",
            "1.4",
        ),
        ("", "", "", "v=1.4", "1.4"),
        ("ext.v = '1.5'", "", "", "v=1.4", "1.4"),
        ("ext.v = '1.5'", "", "ext.w = '1'", "w=1.4", "1.5"),
        ("", "", "if (x) ext.v = '1.5'", "v=1.4", "1.5 | 1.4"),
        ("ext.r = '1.4'", "", "ext.v = r", "", "1.9 | 1.4"),
    ] {
        let got = value(root, pins, app, props);
        assert_eq!(
            got.as_deref(),
            Some(want),
            "{root} / {pins} / {app} / {props}"
        );
    }
    // Of the project itself and each one around it the scripts come first,
    // and then the property file.
    let around = |settings: [&str; 5]| {
        let [root, root_file, mid, mid_file, own_file] = settings;
        let files = [
            ("settings.gradle", "include 'mid', 'mid:app'\n"),
            ("build.gradle", root),
            ("gradle.properties", root_file),
            ("mid/build.gradle", mid),
            ("mid/gradle.properties", mid_file),
            ("mid/app/gradle.properties", own_file),
            ("mid/app/build.gradle", row),
        ];
        let out = run(&files);
        raw(one(&out, "mid/app/build.gradle", "g:a")).map(str::to_string)
    };
    let (root, mid) = ("ext.v = '1.4'", "ext.v = '1.6'");
    for (files, want) in [
        ([root, "v=1.5", mid, "v=1.7", "v=1.8"], "1.8"),
        // Every project has the file of the root as its own.
        ([root, "v=1.5", mid, "v=1.7", ""], "1.5"),
        ([root, "v=1.5", "", "", ""], "1.5"),
        ([root, "", mid, "v=1.7", ""], "1.6"),
        ([root, "", "", "v=1.7", ""], "1.7"),
        ([root, "", "if (x) ext.v = '1.6'", "v=1.7", ""], "1.6 | 1.7"),
        ([root, "", "if (x) ext.v = '1.6'", "", ""], "1.6 | 1.4"),
        ([root, "", "", "", ""], "1.4"),
    ] {
        assert_eq!(around(files).as_deref(), Some(want), "{files:?}");
    }
    // A project's own property is assigned without a name before it, also in a
    // block of something that has none of that name. By Gradle 8.14.
    for (app, props, want) in [
        ("v = '1.7'", "v=1.4", "1.7"),
        ("if (x) v = '1.7'", "v=1.4", "1.7 | 1.4"),
    ] {
        assert_eq!(value("", "", app, props).as_deref(), Some(want), "{app}");
    }
    let text = "publishing { version = '1.7' }\nsubprojects { version = '1.8' }\n\
                dependencies { implementation \"g:a:$version\" }\n";
    let files = [
        ("gradle.properties", "version=1.4\n"),
        ("build.gradle", text),
    ];
    assert_eq!(raw(one(&run(&files), "build.gradle", "g:a")), Some("1.7"));
    // The root project by name.
    for of in ["rootProject.ext.v", "rootProject.v", "rootProject.ext['v']"] {
        let app = format!("ext.v = '1.6'\ndependencies {{ implementation \"g:a:${{{of}}}\" }}\n");
        let files = [
            ("settings.gradle", "include 'app'\n"),
            ("build.gradle", "ext.v = '1.4'\nif (x) ext.v = '1.7'"),
            ("app/build.gradle", app.as_str()),
        ];
        let out = run(&files);
        let d = one(&out, "app/build.gradle", "g:a");
        assert_eq!(raw(d), Some("1.4 | 1.7"), "{of}");
    }
    // A script that is applied reads its own variables first.
    let files = [
        ("settings.gradle", "include 'app'\n"),
        ("build.gradle", ""),
        (
            "gradle/pins.gradle",
            "def v = '1.5'\nconfigurations.all { resolutionStrategy.force \"g:a:$v\" }\n",
        ),
        (
            "app/build.gradle",
            "def v = '1.4'\napply from: '../gradle/pins.gradle'\ndependencies { implementation \"g:a:$v\" }\n",
        ),
    ];
    assert_eq!(said(&files, "app/build.gradle"), ["1.4 & force=1.5 ? "]);
}

/// What one configuration says counts for those that extend it. By Gradle
/// 8.14 and 9.2.
#[test]
fn a_configuration_counts_where_another_extends_it() {
    let none: &[&str] = &[];
    for (scripts, config, want) in [
        ("", "testAnnotationProcessor", &["1.4 ? ", "1.7 ? "][..]),
        ("", "annotationProcessor", &["1.4 ? ", "1.7 ? "]),
        ("", "kapt", &["1.4 ? ", "1.7 ? "]),
        ("", "checkstyle", &["1.4 ? ", "1.7 ? "]),
        (
            "",
            "testFixturesImplementation",
            &["1.4 ? ", "1.4 ? 1.7", "1.7 ? ", "1.7 ? 1.4"],
        ),
        (
            "",
            "testFixturesApi",
            &["1.4 ? ", "1.4 ? 1.7", "1.7 ? ", "1.7 ? 1.4"],
        ),
        ("", "testFixturesCompileOnly", &["1.4 ? ", "1.7 ? "]),
        ("", "madeByAPlugin", &["1.4 ? 1.7", "1.7 ? 1.4"]),
        ("configurations { mine }", "mine", &["1.4 ? ", "1.7 ? "]),
        (
            "configurations {\n  create('mine')\n}",
            "mine",
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "configurations.create('mine')",
            "mine",
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "val mine by configurations.creating",
            "mine",
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine\n implementation.extendsFrom mine }",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations.implementation { extendsFrom(mine) }",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations.implementation.extendsFrom configurations.mine",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations[\"implementation\"].extendsFrom(configurations[\"mine\"])",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations.named(\"implementation\") { extendsFrom(mine) }",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations.implementation.get().extendsFrom(mine)",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations.compileClasspath { extendsFrom(mine) }",
            "mine",
            &["1.4 & 1.7 ? ", "1.4 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine }\nif (x) { configurations.implementation.extendsFrom(mine) }",
            "mine",
            &["1.4 ? 1.7", "1.7 ? "],
        ),
        (
            "configurations { mine }\nconfigurations.mine.extendsFrom(configurations.implementation)",
            "mine",
            &["1.4 ? ", "1.4 & 1.7 ? "],
        ),
        (
            "configurations { mine\n other\n implementation.extendsFrom other\n other.extendsFrom mine }",
            "mine",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
        (
            "configurations { mine\n other }\nif (x) { configurations.other.extendsFrom(configurations.mine) }",
            "mine",
            &["1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        (
            "configurations { mine }\nconfigurations.implementation.extendsFrom(pick())",
            "mine",
            &["1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        (
            "sourceSets { it1 }",
            "it1Implementation",
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "sourceSets { it1 }\nconfigurations { it1Implementation.extendsFrom implementation }",
            "it1Implementation",
            &["1.4 ? ", "1.4 & 1.7 ? "],
        ),
        ("", "compileOnly", &["1.4 & 1.7 ? ", "1.4 ? "]),
        ("", "implementation", &["1.4 & 1.7 ? "]),
    ] {
        let text = format!(
            "{scripts}\ndependencies {{\n  implementation(\"g:a:1.4\")\n  \
             {config}(\"g:a:1.7\")\n}}\n"
        );
        let mut got = said(&[("build.gradle", &text)], "build.gradle");
        got.sort();
        let mut want = want.to_vec();
        want.sort_unstable();
        assert_eq!(got, want, "{scripts} {config}");
    }
    // The fixtures have the `api` of the module, and all of it when they run.
    let plugins = "plugins {\n  id 'java-library'\n  id 'java-test-fixtures'\n}\n";
    for (deps, want) in [
        (
            "api 'g:a:1.4'\n  implementation 'g:a:1.7'",
            &["1.4 & 1.7 ? ", "1.4 ? ", "1.4 ? 1.7", "1.7 ? 1.4"][..],
        ),
        (
            "implementation 'g:a:1.4'\n  compileOnly 'g:a:1.7'",
            &["1.4 & 1.7 ? ", "1.4 ? "],
        ),
        // They are there where anything is declared for them.
        (
            "api 'g:a:1.4'\n  implementation 'g:a:1.7'\n  testFixturesApi 'g:b:1'",
            &["1.4 & 1.7 ? ", "1.4 ? ", "1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        // A strict range binds the project that states it alone.
        (
            "testFixturesApi 'g:a:[1.4,2.0)!!'",
            &["[1.4,2.0)!! ? ", " ? [1.4,2.0)!!"],
        ),
    ] {
        let plugins = if deps.contains("testFixtures") {
            ""
        } else {
            plugins
        };
        let text = format!("{plugins}dependencies {{\n  {deps}\n}}\n");
        let mut got = said(&[("build.gradle", &text)], "build.gradle");
        got.sort();
        let mut want = want.to_vec();
        want.sort_unstable();
        assert_eq!(got, want, "{deps}");
    }
    let text = "dependencies {\n  compileOnly 'g:a:1.4'\n  testImplementation 'g:a:1.7'\n}\n";
    let got = said(&[("build.gradle", text)], "build.gradle");
    assert_eq!(got, ["1.4 ? ", "1.7 ? "]);
    // A script that may be applied says of the configurations what may hold.
    for (apply, want) in [
        ("apply from: 'pins.gradle'", &["1.4 & 1.7 ? ", "1.7 ? "][..]),
        (
            "if (x) { apply from: 'pins.gradle' }",
            &["1.4 ? 1.7", "1.7 ? "],
        ),
    ] {
        let text = format!(
            "configurations {{ mine }}\n{apply}\ndependencies {{\n  \
             implementation 'g:a:1.4'\n  mine 'g:a:1.7'\n}}\n"
        );
        let files = [
            ("build.gradle", text.as_str()),
            (
                "pins.gradle",
                "configurations.implementation.extendsFrom configurations.mine\n",
            ),
        ];
        assert_eq!(said(&files, "build.gradle"), want, "{apply}");
    }
    // The tests have what the fixtures of the project ask for, and no more.
    let text = "dependencies {\n  testFixturesApi 'g:a:1.4'\n  testRuntimeOnly 'g:a:1.7'\n}\n";
    let got = said(&[("build.gradle", text)], "build.gradle");
    assert_eq!(got, ["1.4 ? ", "1.7 ? 1.4"]);
    let alone = "configurations { mine }\ndependencies { mine 'g:a:1.7' }\n";
    assert_eq!(said(&[("build.gradle", alone)], "build.gradle"), none);
}

/// Which version the strategies force, for which configurations, and which of
/// them counts. By Gradle 8.14 and 9.2.
#[test]
fn the_rules_of_a_strategy_are_followed_where_they_are_literal() {
    let all = |rule: &str| format!("configurations.all {{ resolutionStrategy.{rule} }}");
    let each = |body: &str| all(&format!("eachDependency {{ d ->\n    {body}\n  }}"));
    let yes = &["1.4 & force=1.5 ? "][..];
    let maybe = &["1.4 ? force=1.5"][..];
    let any = &["1.4 ? force=?"][..];
    let none = &[][..];
    for (rules, want) in [
        (each("if (d.requested.name == 'a' || d.requested.name == 'b' && d.requested.group == 'h') d.useVersion '1.5'"), yes),
        (
            each("if (d.requested.name == 'a') { d.useVersion('1.5') }")
                + "\n"
                + &all("dependencySubstitution { x }"),
            &["1.4 & force=1.5 ? force=?"],
        ),
        (each("if (d.requested.group == 'g' && d.requested.name == 'a') { d.useVersion('1.5') }"), yes),
        (each("if (d.requested.group == 'g' && d.requested.name == 'a') d.useVersion '1.5'"), yes),
        (each("if (d.requested.name == 'a') { d.useVersion('1.5'); d.because('x') }"), yes),
        (each("if (d.requested.group == 'g') { d.useVersion('1.5') }"), yes),
        (each("if (d.requested.group == 'h') { d.useVersion('1.5') }"), none),
        (each("if (d.requested.name == 'b') { d.useVersion('1.5') }"), none),
        (each("if (d.requested.name == 'a') { d.useVersion('1.5') } else { println(d) }"), yes),
        (each("if (d.requested.name == 'b') { d.useVersion('1.5') } else { d.useVersion('1.6') }"), &["1.4 & force=1.6 ? "]),
        (each("if (d.requested.name == 'a' || x) { d.useVersion('1.5') }"), yes),
        (each("if (d.requested.name == 'a') { if (x) { d.useVersion('1.5') } }"), any),
        (each("if (d.requested.name == 'a') { d.useVersion(x ? '1.5' : '1.6') }"), &["1.4 & force=? ? "]),
        (each("if (x) { return }\n if (d.requested.name == 'a') { d.useVersion('1.5') }"), any),
        (each("if (d.requested.name == 'a') { d.useTarget('g:c:1.5') }"), any),
        (each("println(d)"), none),
        (each("d.useVersion('1.5')"), yes),
        // It says more of the package, or of the request.
        (each("if (d.requested.group == 'g' && d.requested.name != 'c') { d.useVersion('1.5') }"), yes),
        (each("if (d.requested.group.startsWith('g')) { d.useVersion('1.5') }"), yes),
        (each("if (d.requested.name == 'a' && d.requested.version == '1.4') { d.useVersion('1.5') }"), any),
        // The last one of a script counts, and a rule more than a `force`.
        (all("force 'g:a:1.6'") + "\n" + &all("force 'g:a:1.5'"), yes),
        (all("force 'g:a:1.6', 'g:a:1.5'"), yes),
        (
            all("force 'g:a:1.5'") + "\n" + &all("force 'g:b:1.6'"),
            yes,
        ),
        (
            format!("afterEvaluate {{ {} }}\n{}", all("force 'g:a:1.6'"), all("force 'g:a:1.5'")),
            &["1.4 & force=1.5 & force=1.6 ? "],
        ),
        (
            each("if (d.requested.name == 'a') { d.useVersion('1.5') }") + "\n" + &all("force 'g:a:1.6'"),
            yes,
        ),
        (
            each("if (d.requested.name == 'a') { d.useVersion('1.5') }")
                + "\nif (x) { " + &all("force 'g:a:1.6'") + " }",
            yes,
        ),
        // For one configuration.
        ("configurations.compileClasspath { resolutionStrategy.force 'g:a:1.5' }".into(), &["1.4 & force=1.5 ? ", "1.4 ? "]),
        ("configurations.compileClasspath.resolutionStrategy.force 'g:a:1.5'".into(), &["1.4 & force=1.5 ? ", "1.4 ? "]),
        ("configurations.compileClasspath.resolutionStrategy { force 'g:a:1.5' }".into(), &["1.4 & force=1.5 ? ", "1.4 ? "]),
        ("configurations { compileClasspath { resolutionStrategy { force 'g:a:1.5' } } }".into(), &["1.4 & force=1.5 ? ", "1.4 ? "]),
        ("configurations.named('compileClasspath') { resolutionStrategy.force 'g:a:1.5' }".into(), &["1.4 & force=1.5 ? ", "1.4 ? "]),
        ("configurations['compileClasspath'].resolutionStrategy.force 'g:a:1.5'".into(), &["1.4 & force=1.5 ? ", "1.4 ? "]),
        // No classpath, or that of something else.
        ("configurations.implementation { resolutionStrategy.force 'g:a:1.5' }".into(), none),
        ("configurations.other { resolutionStrategy.force 'g:a:1.5' }".into(), none),
        ("buildscript { configurations.all { resolutionStrategy.force 'g:a:1.5' } }".into(), none),
        // Not known which.
        ("configurations.matching { x }.all { resolutionStrategy.force 'g:a:1.5' }".into(), maybe),
        ("configurations.all { if (x) { resolutionStrategy.force 'g:a:1.5' } }".into(), maybe),
        ("def f = { configurations.all { resolutionStrategy.force 'g:a:1.5' } }".into(), maybe),
        ("def f(x) { configurations.all { resolutionStrategy.force 'g:a:1.5' } }".into(), maybe),
        ("x?.run { configurations.all { resolutionStrategy.force 'g:a:1.5' } }".into(), maybe),
        ("x && configurations.all { resolutionStrategy.force 'g:a:1.5' }".into(), maybe),
        ("def v = '1.5'\nconfigurations.all { resolutionStrategy.force \"g:a:$v\" }".into(), yes),
        (
            "def v = '1.5'\nif (x) v = '1.6'\nconfigurations.all { resolutionStrategy.force \"g:a:$v\" }".into(),
            &["1.4 & force=1.5 | force=1.6 ? "],
        ),
        // A condition that has nothing to do with it costs nothing.
        ("if (x) { println(y) }\nif (y) { configurations.all { resolutionStrategy.force 'g:b:1.5' } }".into(), none),
        ("def h(s) { if (s == null) return 1\n return 2 }".into(), none),
        ("[1].each { if (x) { return }\n println(it) }".into(), none),
    ] {
        let text = format!("{rules}\ndependencies {{\n  implementation 'g:a:1.4'\n}}\n");
        let mut got = said(&[("build.gradle", &text)], "build.gradle");
        got.sort();
        let mut want = want.to_vec();
        want.sort_unstable();
        assert_eq!(got, want, "{rules}");
    }
}

/// A dependency in a branch is one, whatever form the branch has.
#[test]
fn a_dependency_in_a_branch_may_hold() {
    let want = &["1.4 ? 1.7"][..];
    for (ext, branch) in [
        (
            ".gradle",
            "switch (x) {\n case 'a': api 'g:a:1.7'\n break\n default: println()\n }",
        ),
        (".gradle", "switch (x) {\n case 'a':\n api 'g:a:1.7'\n }"),
        (".gradle", "switch (x) {\n default: api('g:a:1.7')\n }"),
        (
            ".gradle.kts",
            "when (x) {\n 1 -> api(\"g:a:1.7\")\n else -> println()\n }",
        ),
        (".gradle.kts", "when (x) {\n 1 -> { api(\"g:a:1.7\") }\n }"),
        (".gradle.kts", "x?.run { api(\"g:a:1.7\") }"),
        (".gradle.kts", "x?.y?.also { api(\"g:a:1.7\") }"),
        (".gradle.kts", "x?.let { api(\"g:a:1.7\") }"),
        (".gradle", "x.each { api 'g:a:1.7' }"),
        (".gradle", "if (x) { return }\n api 'g:a:1.7'"),
    ] {
        let file = format!("build{ext}");
        let text = format!("dependencies {{\n  implementation(\"g:a:1.4\")\n  {branch}\n}}\n");
        assert_eq!(said(&[(file.as_str(), &text)], &file), want, "{branch}");
        let out = run(&[(file.as_str(), text.as_str())]);
        assert_eq!(deps(&out, &file, "g:a").len(), 2, "{branch}");
    }
    // What `x` runs it on is not known.
    let text = "dependencies {\n  implementation 'g:a:1.4'\n  x.run { api 'g:a:1.7' }\n}\n";
    assert_eq!(said(&[("build.gradle", text)], "build.gradle"), want);
}

/// Scripts that many projects share are read for each of them only so often:
/// beyond that anything may hold.
#[test]
fn what_many_projects_share_is_read_within_a_budget() {
    let pins: String = (0..3000)
        .map(|i| format!("configurations.all {{ resolutionStrategy.force 'g:x{i}:1' }}\n"))
        .collect();
    let mut files = vec![
        (
            "build.gradle".to_string(),
            "subprojects { apply from: \"$rootDir/pins.gradle\" }\n".to_string(),
        ),
        ("pins.gradle".to_string(), pins),
    ];
    let mut settings = String::new();
    for i in 0..100 {
        settings += &format!("include 'p{i}'\n");
        files.push((format!("p{i}/build.gradle"), APP_ROW.to_string()));
    }
    files.push(("settings.gradle".to_string(), settings));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    let out = run(&files);
    let open = out.together.iter().filter(|t| t.1 == "g:a").count();
    assert!((1..100).contains(&open), "{open}");
    // A chain of scripts ends somewhere.
    let mut files = vec![(
        "build.gradle".to_string(),
        format!("apply from: 's0.gradle'\n{APP_ROW}"),
    )];
    for i in 0..200 {
        files.push((
            format!("s{i}.gradle"),
            format!("apply from: 's{}.gradle'\n", i + 1),
        ));
    }
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    assert_eq!(said(&files, "build.gradle"), ["1.4 ? force=?"]);
}

/// The configurations of a rule can be named in many ways, and one that is not
/// read may be for any. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_rule_counts_however_its_configurations_are_named() {
    let yes = &["1.4 & force=1.5 ? "][..];
    let maybe = &["1.4 ? force=1.5"][..];
    let compile = &["1.4 & force=1.5 ? ", "1.4 ? "][..];
    let compile_maybe = &["1.4 ? ", "1.4 ? force=1.5"][..];
    let any = &["1.4 ? force=?"][..];
    let none = &[][..];
    let f = "force(\"g:a:1.5\")";
    let groovy: Vec<(String, &[&str])> = vec![
        (
            format!("configurations.all {{ it.resolutionStrategy {{ {f} }} }}"),
            yes,
        ),
        (
            format!("configurations.all {{ it.resolutionStrategy.{f} }}"),
            yes,
        ),
        (
            format!("configurations.all {{ c -> c.resolutionStrategy {{ {f} }} }}"),
            yes,
        ),
        (
            format!("configurations.all {{ Configuration c -> c.resolutionStrategy.{f} }}"),
            yes,
        ),
        (
            format!("configurations.configureEach {{ c -> c.resolutionStrategy {{ {f} }} }}"),
            yes,
        ),
        (
            format!("configurations.all {{ c -> c.resolutionStrategy {{ s -> s.{f} }} }}"),
            yes,
        ),
        (
            format!("configurations.all\n{{\n it.resolutionStrategy\n {{\n {f} }}\n}}"),
            yes,
        ),
        (
            format!("configurations.all({{ it.resolutionStrategy({{ {f} }}) }})"),
            yes,
        ),
        (
            format!("configurations {{ all {{ it.resolutionStrategy.{f} }} }}"),
            yes,
        ),
        (
            format!("project.configurations.all {{ delegate.resolutionStrategy.{f} }}"),
            yes,
        ),
        (
            format!("configurations.all {{ def s = it.resolutionStrategy\n s.{f} }}"),
            yes,
        ),
        (
            "configurations.all { it.resolutionStrategy.eachDependency { d -> \
             if (d.requested.name == 'a') d.useVersion '1.5' } }"
                .into(),
            yes,
        ),
        // Those that are made later have it not.
        (
            format!("configurations.each {{ it.resolutionStrategy {{ {f} }} }}"),
            maybe,
        ),
        (
            format!("configurations.each {{ c -> c.resolutionStrategy.{f} }}"),
            maybe,
        ),
        (
            format!("configurations.all*.resolutionStrategy {{ {f} }}"),
            maybe,
        ),
        (format!("configurations*.resolutionStrategy*.{f}"), maybe),
        (
            format!("for (c in configurations) {{ c.resolutionStrategy.{f} }}"),
            maybe,
        ),
        (
            format!("configurations {{ matching {{ x }}.all {{ resolutionStrategy.{f} }} }}"),
            maybe,
        ),
        (
            format!("configurations.findAll {{ x }}.each {{ it.resolutionStrategy.{f} }}"),
            maybe,
        ),
        (
            format!("configurations.getByName(x).resolutionStrategy.{f}"),
            maybe,
        ),
        (format!("configurations[x].resolutionStrategy.{f}"), maybe),
        (format!("def c = pick()\nc.resolutionStrategy.{f}"), maybe),
        (format!("def pin(c) {{ c.resolutionStrategy.{f} }}"), maybe),
        (format!("ext.pin = {{ {f} }}"), maybe),
        (
            format!(
                "[configurations.compileClasspath, configurations.api].each {{ it.resolutionStrategy.{f} }}"
            ),
            maybe,
        ),
        (
            format!(
                "def c = configurations.compileClasspath\nc = configurations.api\nc.resolutionStrategy.{f}"
            ),
            maybe,
        ),
        // With a name for the element there is no `it`, and the second one is
        // no element.
        (
            format!("configurations.all {{ c -> it.resolutionStrategy.{f} }}"),
            maybe,
        ),
        (
            format!("configurations.all {{ c, i -> i.resolutionStrategy.{f} }}"),
            maybe,
        ),
        // One, by its name or that of a variable.
        (
            format!("def c = configurations.compileClasspath\nc.resolutionStrategy.{f}"),
            compile,
        ),
        (
            format!("configurations.compileClasspath {{ it.resolutionStrategy.{f} }}"),
            compile,
        ),
        (
            format!("configurations {{ compileClasspath {{ c -> c.resolutionStrategy.{f} }} }}"),
            compile,
        ),
        (
            format!("configurations.compileClasspath.with {{ resolutionStrategy.{f} }}"),
            compile,
        ),
        (
            format!("configure(configurations.compileClasspath) {{ resolutionStrategy.{f} }}"),
            compile,
        ),
        (
            format!(
                "['compileClasspath', 'x'].each {{ configurations[it].resolutionStrategy.{f} }}"
            ),
            compile_maybe,
        ),
        (
            format!(
                "['compileClasspath'].each {{ n -> configurations.named(n) {{ resolutionStrategy.{f} }} }}"
            ),
            compile_maybe,
        ),
        (
            format!(
                "def l = [configurations.compileClasspath]\nl << y\nl.each {{ it.resolutionStrategy.{f} }}"
            ),
            maybe,
        ),
        (
            format!(
                "configurations.named('compileClasspath').configure {{ it.resolutionStrategy.{f} }}"
            ),
            compile,
        ),
        // The build script has its own.
        (
            format!("buildscript.configurations.all {{ resolutionStrategy.{f} }}"),
            none,
        ),
        // What is said of a configuration in ways that are not followed.
        ("configurations.api.withDependencies { x }".into(), any),
        (
            "configurations.api.dependencyConstraints.add(x)".into(),
            any,
        ),
        ("configurations.api.dependencies.add(x)".into(), any),
        ("configurations*.dependencies*.add(x)".into(), any),
        ("configurations.api.defaultDependencies { x }".into(), any),
        (
            "configurations.compileOnly.withDependencies { x }".into(),
            &["1.4 ? ", "1.4 ? force=?"],
        ),
        // For one that nothing extends it changes nothing else.
        (
            "configurations { mine }\nconfigurations.mine.defaultDependencies { x }".into(),
            none,
        ),
        (
            "configurations { mine { defaultDependencies { x } } }".into(),
            none,
        ),
        (
            "configurations { mine }\nconfigurations.mine.dependencies.add(x)\n\
             configurations.api.extendsFrom(configurations.mine)"
                .into(),
            any,
        ),
        ("configurations.api.dependencyConstraints << x".into(), any),
        (
            "configurations*.dependencyConstraints*.addAll(x)".into(),
            any,
        ),
        (
            "configurations.matching { x }.all { it.withDependencies { y } }".into(),
            any,
        ),
        (
            "configurations.all { it.resolutionStrategy.dependencySubstitution { x } }".into(),
            any,
        ),
        (
            "configurations.all { c -> c.resolutionStrategy.componentSelection { x } }".into(),
            any,
        ),
        // And what only reads them.
        (
            "configurations.api.dependencyConstraints.each { println it }".into(),
            none,
        ),
        (
            "configurations.api.dependencies.each { println it }".into(),
            none,
        ),
        ("components.all { withDependencies { x } }".into(), none),
    ];
    let kotlin: Vec<(String, &[&str])> = vec![
        (
            format!("configurations.all {{ this.resolutionStrategy {{ {f} }} }}"),
            yes,
        ),
        (
            format!("configurations.configureEach {{ this.resolutionStrategy.{f} }}"),
            yes,
        ),
        (
            format!("configurations.configureEach {{ this@configureEach.resolutionStrategy.{f} }}"),
            yes,
        ),
        (
            format!("configurations.all {{ resolutionStrategy {{ this.{f} }} }}"),
            yes,
        ),
        (
            format!("configurations.forEach {{ it.resolutionStrategy.{f} }}"),
            maybe,
        ),
        (
            format!("configurations.named(\"compileClasspath\") {{ this.resolutionStrategy.{f} }}"),
            compile,
        ),
        (
            format!(
                "val compileClasspath by configurations.getting\ncompileClasspath.resolutionStrategy.{f}"
            ),
            compile,
        ),
        (
            format!(
                "listOf(\"compileClasspath\").forEach {{ configurations.named(it) {{ resolutionStrategy.{f} }} }}"
            ),
            compile_maybe,
        ),
    ];
    let all = groovy.iter().map(|c| ("build.gradle", c));
    for (file, (rule, want)) in all.chain(kotlin.iter().map(|c| ("build.gradle.kts", c))) {
        let text = format!("dependencies {{\n  implementation(\"g:a:1.4\")\n}}\n{rule}\n");
        let mut got = said(&[(file, &text)], file);
        got.sort();
        let mut want = want.to_vec();
        want.sort_unstable();
        assert_eq!(got, want, "{file}: {rule}");
    }
}

/// What the root script says of `g:a` for `app` and for itself.
fn said_by_root(ext: &str, root: &str, more: &[(&str, &str)]) -> (Vec<String>, Vec<String>) {
    let (settings, build, app, lib) = (
        format!("settings{ext}"),
        format!("build{ext}"),
        format!("app/build{ext}"),
        format!("lib/build{ext}"),
    );
    let root = format!("{APP_ROW}{root}\n");
    let mut files = vec![
        (settings.as_str(), "include(\"app\", \"lib\")\n"),
        (build.as_str(), root.as_str()),
        (app.as_str(), APP_ROW),
        (lib.as_str(), APP_ROW),
    ];
    files.extend_from_slice(more);
    (said(&files, &app), said(&files, &build))
}

const YES: &[&str] = &["1.4 & force=1.5 ? "];
const MAYBE: &[&str] = &["1.4 ? force=1.5"];
const NO: &[&str] = &[];

/// A rule is for the projects that it is called on, however they are named.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_rule_counts_for_the_projects_that_it_is_called_on() {
    let rule = FORCE_5.trim_end();
    for (block, app, root) in [
        (format!("project(':app').{rule}"), YES, NO),
        (format!("project(':lib').{rule}"), NO, NO),
        (format!("rootProject.{rule}"), NO, YES),
        (format!("this.{rule}"), NO, YES),
        (format!("subprojects {{ p -> p.{rule} }}"), YES, NO),
        (format!("subprojects {{ project.{rule} }}"), YES, NO),
        (format!("allprojects {{ it.{rule} }}"), YES, YES),
        (format!("subprojects {{ this.{rule} }}"), NO, YES),
        (format!("subprojects {{ rootProject.{rule} }}"), NO, YES),
        // A closure in it may be run or not.
        (format!("subprojects.each {{ p -> p.{rule} }}"), MAYBE, NO),
        (format!("subprojects.each {{ {rule} }}"), NO, MAYBE),
        (format!("for (p in subprojects) {{ p.{rule} }}"), MAYBE, NO),
        (
            format!("for (Project p : allprojects) {{ p.{rule} }}"),
            MAYBE,
            MAYBE,
        ),
        (
            format!("subprojects.findAll {{ it.name != 'app' }}.each {{ p -> p.{rule} }}"),
            NO,
            NO,
        ),
        (
            format!("[project(':app')].each {{ p -> p.{rule} }}"),
            MAYBE,
            NO,
        ),
        (format!("def pin(p) {{ p.{rule} }}"), MAYBE, MAYBE),
        (format!("x.each {{ p -> p.{rule} }}"), MAYBE, MAYBE),
        (
            format!("configure([project(':'), project(':app')]) {{ {rule} }}"),
            YES,
            YES,
        ),
        (
            format!("configure(subprojects - project(':lib')) {{ {rule} }}"),
            YES,
            NO,
        ),
        (
            format!("configure(subprojects + rootProject) {{ {rule} }}"),
            MAYBE,
            MAYBE,
        ),
        (
            format!("def l = [project(':lib')]\nconfigure(l) {{ {rule} }}"),
            NO,
            NO,
        ),
        (
            format!("def l = [project(':lib')]\nl << x\nconfigure(l) {{ {rule} }}"),
            MAYBE,
            MAYBE,
        ),
        (
            format!(
                "def l = subprojects.findAll {{ it.name == 'app' }}\nconfigure(l) {{ {rule} }}"
            ),
            YES,
            NO,
        ),
        // The closure is called with the project, and its names are those of
        // the script.
        (
            format!("project(':app').afterEvaluate {{ {rule} }}"),
            NO,
            YES,
        ),
        (
            format!("project(':app').afterEvaluate {{ it.{rule} }}"),
            YES,
            NO,
        ),
        (format!("project(':app').with {{ {rule} }}"), YES, NO),
        (
            format!("subprojects {{ afterEvaluate {{ p -> p.{rule} }} }}"),
            YES,
            NO,
        ),
        (format!("afterEvaluate {{ p -> p.{rule} }}"), NO, YES),
        // Any project can run what is kept in a property.
        (format!("ext.pin = {{ {rule} }}"), MAYBE, MAYBE),
        (format!("def pin = {{ {rule} }}"), NO, MAYBE),
        ("def s = pick()\ns.force('g:a:1.5')".into(), MAYBE, MAYBE),
        // Nothing says for which project and which configurations.
        (
            "project(':app') { pin { force('g:a:1.5') } }".into(),
            MAYBE,
            MAYBE,
        ),
        // The path counts from another project there.
        (
            format!("subprojects {{ project('app').{rule} }}"),
            MAYBE,
            MAYBE,
        ),
        // Those right below it.
        (
            format!("configure(childProjects.values()) {{ {rule} }}"),
            YES,
            NO,
        ),
        (format!("gradle.rootProject {{ {rule} }}"), NO, YES),
        (format!("gradle.allprojects {{ p -> p.{rule} }}"), YES, YES),
    ] {
        let got = said_by_root(".gradle", &block, &[]);
        assert_eq!(
            (&got.0[..], &got.1[..]),
            (&strings(app)[..], &strings(root)[..]),
            "{block}"
        );
    }
    for (block, app, root) in [
        (format!("subprojects.forEach {{ it.{rule} }}"), MAYBE, NO),
        (format!("subprojects.forEach {{ {rule} }}"), NO, MAYBE),
        (format!("with(project(\":app\")) {{ {rule} }}"), YES, NO),
        // `it` is that of the block around one that has a receiver.
        (
            format!("subprojects.forEach {{ with(x) {{ it.{rule} }} }}"),
            MAYBE,
            NO,
        ),
        // `apply` is a method of the project itself, and takes no such block.
        (format!("project(\":app\").apply {{ {rule} }}"), NO, YES),
        (format!("fun Project.pin() {{ {rule} }}"), MAYBE, MAYBE),
        (format!("subprojects {{ this.{rule} }}"), YES, NO),
        (
            format!("allprojects {{ this@allprojects.{rule} }}"),
            YES,
            YES,
        ),
    ] {
        let got = said_by_root(".gradle.kts", &block, &[]);
        assert_eq!(
            (&got.0[..], &got.1[..]),
            (&strings(app)[..], &strings(root)[..]),
            "{block}"
        );
    }
    // Of a project that is no parent of it.
    let lib = [(
        "lib/build.gradle",
        "project(':app') { configurations.all { resolutionStrategy.force 'g:a:1.5' } }\n",
    )];
    assert_eq!(said_by_root(".gradle", "", &lib).0, YES);
}

fn strings(all: &[&str]) -> Vec<String> {
    all.iter().map(|s| (*s).to_string()).collect()
}

/// A filter leaves out the projects that do not meet it; one that is not read
/// may leave out any. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_filter_of_projects_is_read_or_open() {
    for (filter, want) in [
        ("it.name != 'lib'", YES),
        ("it.name != 'app'", NO),
        ("it.name == 'app'", YES),
        ("it.name == 'lib'", NO),
        ("it.path != ':app'", NO),
        ("it.path == ':app'", YES),
        ("p -> p.name != 'app'", NO),
        ("Project p -> p.name != 'lib'", YES),
        ("p -> it.name != 'app'", MAYBE),
        ("p, q -> p.name != 'app'", MAYBE),
        ("return it.name != 'app'", NO),
        ("it.name in ['app', 'x']", YES),
        ("it.name in ['lib', 'x']", NO),
        ("it.name in ['lib', x]", MAYBE),
        ("!(it.name in ['app'])", NO),
        ("it.path in [':app']", YES),
        ("!['app'].contains(it.name)", NO),
        ("['app'].contains(it.name)", YES),
        ("it.name.startsWith('a')", YES),
        ("it.name.startsWith('l')", NO),
        ("it.name.endsWith('pp')", YES),
        ("it.name.equals('lib')", NO),
        ("it.name.equals('app')", YES),
        ("it.name.equals('ap')", NO),
        ("!it.name == 'app'", MAYBE),
        ("!it.name.equals('app')", NO),
        ("it.path.equals(':app')", YES),
        ("it.path.equals('app')", NO),
        ("it.path.startsWith(':app')", MAYBE),
        ("'app'.equals(it.name)", MAYBE),
        // One that is not known stays so with a `!`, and beside another one
        // that does not decide.
        ("!x", MAYBE),
        ("!(x)", MAYBE),
        ("!(x && it.name == 'app')", MAYBE),
        ("!(x && it.name == 'lib')", YES),
        ("!(x || it.name == 'app')", NO),
        ("!(x || it.name == 'lib')", MAYBE),
        ("x && it.name == 'app'", MAYBE),
        ("x && it.name == 'lib'", NO),
        ("x || it.name == 'app'", YES),
        ("x || it.name == 'lib'", MAYBE),
        ("x && y", MAYBE),
        ("x || y", MAYBE),
        ("(x || it.name == 'app') && it.name != 'lib'", YES),
        ("it.name.contains('ap')", YES),
        ("it.name.contains('lib')", NO),
        ("!it.name.contains('app')", NO),
        ("it.name == 'lib' || it.name == 'app'", YES),
        ("it.name == 'lib' || it.name == 'x'", NO),
        ("it.name == 'lib' || x", MAYBE),
        ("it.name == 'app' || x", YES),
        ("it.name != 'lib' && it.name != 'x'", YES),
        ("it.name != 'app' && x", NO),
        ("it.name != 'lib' && x", MAYBE),
        ("(it.name != 'lib') && (it.path != ':x')", YES),
        ("it.name != x", MAYBE),
        ("it.name > 'x'", MAYBE),
        ("it.name =~ 'app'", MAYBE),
        ("it.file('x').exists()", MAYBE),
        ("!it.file('x').exists()", MAYBE),
        ("it.plugins.hasPlugin('java')", MAYBE),
        ("", MAYBE),
    ] {
        // The same whether the block has the rule, or a plugin or a script that
        // it applies.
        let conv = [
            ("buildSrc/src/main/groovy/my.conv.gradle", FORCE_5),
            ("pins.gradle", FORCE_5),
        ];
        for body in [
            FORCE_5.trim_end(),
            "apply plugin: 'my.conv'",
            "apply from: \"$rootDir/pins.gradle\"",
        ] {
            let block = format!("configure(subprojects.findAll {{ {filter} }}) {{ {body} }}");
            assert_eq!(said_by_root(".gradle", &block, &conv).0, want, "{block}");
        }
    }
}

/// The same in Kotlin.
#[test]
fn a_filter_in_kotlin_is_read_or_open() {
    let rule = FORCE_5.trim_end();
    for (filter, want) in [
        ("it.name !in listOf(\"app\")", NO),
        ("it.name !in setOf(\"lib\")", YES),
        ("it.name in listOf(\"app\")", YES),
        ("it.path !in listOf(\":app\")", NO),
        ("it.name !in listOf(\"lib\", x)", MAYBE),
        ("it.name !in x", MAYBE),
        ("p -> p.name != \"app\"", NO),
        ("!listOf(\"app\").contains(it.name)", NO),
    ] {
        let block = format!("configure(subprojects.filter {{ {filter} }}) {{ {rule} }}");
        assert_eq!(said_by_root(".gradle.kts", &block, &[]).0, want, "{block}");
    }
}

/// What a convention plugin says is certain for the projects that surely get
/// it. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_convention_plugin_counts_where_it_is_applied() {
    let conv = [("buildSrc/src/main/groovy/my.conv.gradle", FORCE_5)];
    let either = MAYBE;
    for (block, app, root) in [
        (
            "configure([project(':lib')]) { apply plugin: 'my.conv' }",
            NO,
            NO,
        ),
        (
            "configure([project(':app')]) { apply plugin: 'my.conv' }",
            YES,
            NO,
        ),
        (
            "configure(allprojects) { apply plugin: 'my.conv' }",
            YES,
            YES,
        ),
        ("subprojects { apply plugin: 'my.conv' }", YES, NO),
        ("subprojects { p -> p.apply plugin: 'my.conv' }", YES, NO),
        ("subprojects { apply { plugin 'my.conv' } }", YES, NO),
        ("subprojects*.apply plugin: 'my.conv'", YES, NO),
        ("project(':app').apply plugin: 'my.conv'", YES, NO),
        ("project(':lib').apply plugin: 'my.conv'", NO, NO),
        ("project(':app').plugins.apply('my.conv')", YES, NO),
        ("project(':app') { pluginManager.apply 'my.conv' }", YES, NO),
        ("apply plugin: 'my.conv'", NO, YES),
        (
            "if (x) { subprojects { apply plugin: 'my.conv' } }",
            MAYBE,
            NO,
        ),
        (
            "subprojects { if (x) { apply plugin: 'my.conv' } }",
            MAYBE,
            NO,
        ),
        // Which it is cannot be told.
        ("subprojects { apply plugin: x }", MAYBE, NO),
        ("apply plugin: x", NO, MAYBE),
        ("apply plugin: MyPlugin", NO, NO),
        ("plugins { id 'my.conv' }", NO, YES),
        ("plugins { id 'my.conv' apply false }", NO, NO),
        (
            "plugins { id('my.conv').apply(false) }\nsubprojects { apply plugin: 'my.conv' }",
            YES,
            NO,
        ),
        // In a closure inside of the block Gradle 7 and 8 apply it to the
        // project of the script, and Gradle 9 to that of the block.
        (
            "subprojects { afterEvaluate { apply plugin: 'my.conv' } }",
            either,
            either,
        ),
        (
            "subprojects { plugins.withId('java') { apply plugin: 'my.conv' } }",
            either,
            either,
        ),
        (
            "subprojects { p -> p.afterEvaluate { apply plugin: 'my.conv' } }",
            either,
            either,
        ),
        (
            "subprojects { p -> afterEvaluate { p.apply plugin: 'my.conv' } }",
            YES,
            NO,
        ),
    ] {
        let got = said_by_root(".gradle", block, &conv);
        assert_eq!(
            (&got.0[..], &got.1[..]),
            (&strings(app)[..], &strings(root)[..]),
            "{block}"
        );
    }
    // By an alias of a catalog.
    let catalog = [
        (
            "gradle/libs.versions.toml",
            "[plugins]\nmy-conv = { id = \"my.conv\" }\nother = \"x.y:1\"\n",
        ),
        ("buildSrc/src/main/kotlin/my.conv.gradle.kts", FORCE_5),
    ];
    for (block, want) in [
        ("plugins { alias(libs.plugins.my.conv) }", YES),
        ("apply(plugin = libs.plugins.my.conv.get().pluginId)", YES),
        ("plugins { alias(libs.plugins.my.conv) apply false }", NO),
        ("plugins { alias(libs.plugins.other) }", NO),
    ] {
        assert_eq!(
            said_by_root(".gradle.kts", block, &catalog).1,
            want,
            "{block}"
        );
    }
}

/// The settings script can say something of a project too. What it says in ways
/// that are not followed leaves the project open.
#[test]
fn a_settings_script_configures_projects() {
    let any = &["1.4 ? force=?"][..];
    let rule = FORCE_5.trim_end();
    for (settings, app, root) in [
        (format!("gradle.allprojects {{ {rule} }}"), YES, YES),
        (format!("gradle.rootProject {{ {rule} }}"), NO, YES),
        (
            format!("gradle.beforeProject {{ p -> p.{rule} }}"),
            MAYBE,
            MAYBE,
        ),
        (
            "gradle.allprojects { dependencies { constraints { api 'g:a:1.7' } } }".into(),
            any,
            any,
        ),
        (
            "gradle.rootProject { dependencies.add('api', 'g:a:1.7') }".into(),
            NO,
            any,
        ),
        (
            "gradle.allprojects { apply from: 'x.gradle' }".into(),
            any,
            any,
        ),
        ("gradle.rootProject { apply plugin: 'x' }".into(), NO, any),
        // It is not there to be read.
        ("apply from: 'x.gradle'".into(), any, any),
        (
            "pluginManagement { plugins { id 'x' version '1' } }".into(),
            NO,
            NO,
        ),
    ] {
        let settings = format!("include 'app'\n{settings}\n");
        let files = [
            ("settings.gradle", settings.as_str()),
            ("build.gradle", APP_ROW),
            ("app/build.gradle", APP_ROW),
        ];
        assert_eq!(said(&files, "app/build.gradle"), app, "{settings}");
        assert_eq!(said(&files, "build.gradle"), root, "{settings}");
    }
}

/// The names of the modules that have a row of `coord`.
fn modules_with(files: &[(&str, &str)], coord: &str) -> Vec<String> {
    let out = run(files);
    let of = |d: &&Dependency| d.coordinate.name == coord;
    let mut all: Vec<String> = (out.dependencies.iter().filter(of))
        .map(|d| out.modules[d.module.0 as usize].manifest_path.clone())
        .collect();
    all.sort();
    all
}

/// A dependency is one of the project whose `dependencies` it is in.
#[test]
fn a_dependency_belongs_to_the_project_of_its_block() {
    let (root, app, lib) = ("build.gradle", "app/build.gradle", "lib/build.gradle");
    let dep = "implementation('g:c:1')";
    for (block, want) in [
        // A loop over projects declares for the project around it.
        (
            format!("dependencies {{ subprojects.each {{ {dep} }} }}"),
            vec![root],
        ),
        (
            format!("dependencies {{ subprojects.forEach {{ p -> {dep} }} }}"),
            vec![root],
        ),
        (
            format!("subprojects.each {{ dependencies {{ {dep} }} }}"),
            vec![root],
        ),
        (
            format!("subprojects.each {{ p -> p.dependencies {{ {dep} }} }}"),
            vec![app, lib],
        ),
        (
            format!("subprojects {{ dependencies {{ allprojects.each {{ {dep} }} }} }}"),
            vec![app, lib],
        ),
        (
            format!("configure([project(':'), project(':app')]) {{ dependencies {{ {dep} }} }}"),
            vec![app, root],
        ),
        (
            format!("configure([project(':app')]) {{ dependencies {{ {dep} }} }}"),
            vec![app],
        ),
        (
            format!("allprojects {{ dependencies {{ {dep} }} }}"),
            vec![app, root, lib],
        ),
        (
            format!("project(':app').dependencies {{ {dep} }}"),
            vec![app],
        ),
        (
            "project(':app').dependencies.add('api', 'g:c:1')".into(),
            vec![app],
        ),
        ("dependencies.add('api', 'g:c:1')".into(), vec![root]),
        (
            "project.dependencies.add('api', 'g:c:1')".into(),
            vec![root],
        ),
        ("dependencies.implementation 'g:c:1'".into(), vec![root]),
        ("dependencies.create('g:c:1')".into(), vec![]),
        ("def d = dependencies.create('g:c:1')".into(), vec![]),
        (
            "dependencies { implementation(['g:c:1', 'g:d:1']) }".into(),
            vec![root],
        ),
        (
            "dependencies { implementation([[group: 'g', name: 'd'], [group: 'g', name: 'c']]) }"
                .into(),
            vec![root],
        ),
        (
            "dependencies { implementation([group: 'g', name: 'c', version: '1']) }".into(),
            vec![root],
        ),
        (
            "dependencies { implementation([group: 'g', name: 'd'], [group: 'g', name: 'c']) }"
                .into(),
            vec![root],
        ),
    ] {
        let files = [
            ("settings.gradle", "include 'app', 'lib'\n"),
            (root, block.as_str()),
            (app, ""),
            (lib, ""),
        ];
        assert_eq!(modules_with(&files, "g:c"), want, "{block}");
    }
    // Of a project between the root and the others, and of one beside them.
    let files = |mid: &'static str| {
        [
            ("settings.gradle", "include 'mid', 'mid:app', 'lib'\n"),
            ("build.gradle", ""),
            ("mid/build.gradle", mid),
            ("mid/app/build.gradle", ""),
            ("lib/build.gradle", ""),
        ]
    };
    for (mid, want) in [
        (
            "subprojects { dependencies { api 'g:c:1' } }",
            vec!["mid/app/build.gradle"],
        ),
        ("rootProject.dependencies.api 'g:c:1'", vec!["build.gradle"]),
        (
            "project(':lib') { dependencies { api 'g:c:1' } }",
            vec!["lib/build.gradle"],
        ),
        (
            "project(':x') { dependencies { api 'g:c:1' } }",
            vec!["mid/build.gradle"],
        ),
        ("dependencies { api 'g:c:1' }", vec!["mid/build.gradle"]),
    ] {
        assert_eq!(modules_with(&files(mid), "g:c"), want, "{mid}");
    }
    // `buildSrc` and an included build are builds of their own.
    let files = [
        ("settings.gradle", "include 'app'\nincludeBuild 'logic'\n"),
        (
            "build.gradle",
            "allprojects { dependencies { api 'g:c:1' } }",
        ),
        ("app/build.gradle", ""),
        ("logic/build.gradle", ""),
        ("buildSrc/build.gradle", ""),
    ];
    assert_eq!(
        modules_with(&files, "g:c"),
        ["app/build.gradle", "build.gradle"]
    );
}

/// The dependencies of a convention plugin are those of the projects that get
/// it, whichever script applies it.
#[test]
fn the_dependencies_of_a_convention_plugin_go_where_it_is_applied() {
    let (root, app, lib) = ("build.gradle", "app/build.gradle", "lib/build.gradle");
    let conv = "buildSrc/src/main/groovy/my.conv.gradle";
    for (script, want) in [
        ("apply plugin: 'my.conv'", vec![root]),
        ("plugins { id 'my.conv' }", vec![root]),
        ("plugins { id 'my.conv' apply false }", vec![]),
        ("apply { plugin 'my.conv' }", vec![root]),
        ("pluginManager.apply 'my.conv'", vec![root]),
        ("subprojects { apply plugin: 'my.conv' }", vec![app, lib]),
        (
            "allprojects { apply plugin: 'my.conv' }",
            vec![app, root, lib],
        ),
        ("project(':app') { apply plugin: 'my.conv' }", vec![app]),
        (
            "configure(subprojects.findAll { it.name != 'lib' }) { apply plugin: 'my.conv' }",
            vec![app],
        ),
        ("subprojects { apply plugin: 'my.outer' }", vec![app, lib]),
        ("subprojects { apply plugin: x }", vec![]),
    ] {
        let files = [
            ("settings.gradle", "include 'app', 'lib'\n"),
            (root, script),
            (app, ""),
            (lib, ""),
            (conv, "dependencies { api 'g:c:1' }\n"),
            (
                "buildSrc/src/main/groovy/my.outer.gradle",
                "plugins { id 'my.conv' }\n",
            ),
        ];
        assert_eq!(modules_with(&files, "g:c"), want, "{script}");
    }
}

/// Dependencies and constraints that are added in one call count like others.
#[test]
fn a_dependency_that_is_added_in_a_call_counts() {
    for (add, want) in [
        (
            "dependencies.add('implementation', 'g:a:1.7')",
            &["1.4 & 1.7 ? "][..],
        ),
        (
            "dependencies.add('testImplementation', 'g:a:1.7')",
            &["1.4 & 1.7 ? ", "1.4 ? "],
        ),
        (
            "dependencies.add('api', 'g:a') { version { strictly '1.3' } }",
            &["1.4 & strictly=1.3 ? "],
        ),
        (
            "dependencies.constraints.add('api', 'g:a:1.7')",
            &["1.4 & 1.7 ? "],
        ),
        (
            "dependencies.constraints { api 'g:a:1.7' }",
            &["1.4 & 1.7 ? "],
        ),
        ("project.dependencies { api 'g:a:1.7' }", &["1.4 & 1.7 ? "]),
        ("if (x) dependencies.add('api', 'g:a:1.7')", &["1.4 ? 1.7"]),
        (
            "dependencies { api(['g:a:1.7', 'g:b:1']) }",
            &["1.4 & 1.7 ? "],
        ),
        (
            "dependencies { api([group: 'g', name: 'a', version: '1.7']) }",
            &["1.4 & 1.7 ? "],
        ),
        (
            "dependencies { api(['g:a']) { version { strictly '1.7' } } }",
            &["1.4 & strictly=1.7 ? "],
        ),
        (
            "configurations.all { resolutionStrategy.force(['g:b:1', 'g:a:1.5']) }",
            &["1.4 & force=1.5 ? "],
        ),
        (
            "configurations.all { resolutionStrategy.force(x) }",
            &["1.4 ? force=?"],
        ),
    ] {
        let text = format!("{APP_ROW}{add}\n");
        let mut got = said(&[("build.gradle", &text)], "build.gradle");
        got.sort();
        assert_eq!(got, want, "{add}");
    }
}

/// What `compileOnlyApi` has is there for the tests to compile with, too. By
/// Gradle 7.6, 8.14 and 9.2.
#[test]
fn the_tests_compile_with_what_is_api_for_compiling() {
    let text = "dependencies {\n  compileOnlyApi 'g:a:1.4'\n  testImplementation 'g:a:1.7'\n}\n";
    let got = said(&[("build.gradle", text)], "build.gradle");
    assert_eq!(got, ["1.4 ? ", "1.4 & 1.7 ? ", "1.7 ? "]);
}

/// A variable that is a configuration made under another name.
#[test]
fn a_configuration_in_a_variable_can_extend_another() {
    let deps = "dependencies {\n  implementation(\"g:a:1.4\")\n  mine(\"g:a:1.7\")\n}\n";
    for (file, make, want) in [
        (
            "build.gradle",
            "def c = configurations.create('mine')\nconfigurations.api.extendsFrom(c)",
            &["1.4 ? 1.7", "1.7 ? 1.4"][..],
        ),
        (
            "build.gradle",
            "configurations { mine }\nconfigurations.all { extendsFrom(configurations.mine) }",
            &["1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        (
            "build.gradle",
            "configurations { mine }\nconfigurations[x].extendsFrom(configurations.mine)",
            &["1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        (
            "build.gradle",
            "configurations { mine }\nconfigurations.implementation.setExtendsFrom([configurations.mine])",
            &["1.4 ? 1.7", "1.7 ? 1.4"],
        ),
        (
            "build.gradle.kts",
            "val mine: Configuration by configurations.creating",
            &["1.4 ? ", "1.7 ? "],
        ),
        (
            "build.gradle.kts",
            "val mine: Configuration by configurations.creating\nconfigurations.implementation { extendsFrom(mine) }",
            &["1.4 & 1.7 ? ", "1.7 ? "],
        ),
    ] {
        let text = format!("{make}\n{deps}");
        assert_eq!(said(&[(file, &text)], file), want, "{make}");
    }
}

/// Only a property of a project is one: a file that the script reads has its
/// own.
#[test]
fn a_property_of_a_file_is_not_that_of_the_project() {
    for (expr, want) in [
        ("property('v')", Some("1.7")),
        ("project.property('v')", Some("1.7")),
        ("findProperty('v')", Some("1.7")),
        ("project.findProperty('v').toString()", Some("1.7")),
        ("rootProject.findProperty('v')", Some("1.7")),
        ("providers.gradleProperty('v').get()", Some("1.7")),
        ("project.properties['v']", Some("1.7")),
        ("ext['v']", Some("1.7")),
        ("project.ext.get('v')", Some("1.7")),
        ("(project.property('v') as String)", Some("1.7")),
        ("property('v').toString().trim()", Some("1.7")),
        ("findProperty('v') ?: '1.4'", Some("1.7")),
        (
            "providers.gradleProperty('v').getOrElse('1.4')",
            Some("1.7"),
        ),
        ("hasProperty('v') ? v : '1.4'", Some("1.7")),
        (
            "project.hasProperty('v') ? project.property('v') : '1.4'",
            Some("1.7"),
        ),
        ("project.hasProperty('v') ? '1.4' : '1.5'", None),
        ("project.hasProperty('v') ? project.w : '1.5'", None),
        ("props.getProperty('v')", None),
        ("props.get('v')", None),
        ("props['v']", None),
        ("System.getProperty('v')", None),
        ("providers.systemProperty('v').get()", None),
        ("props.property('v')", None),
        ("property('v').replace('7', '8')", None),
    ] {
        let text = format!("def props = load()\ndependencies {{\n  api \"g:a:${{{expr}}}\"\n}}\n");
        let files = [
            ("gradle.properties", "v=1.7\n"),
            ("build.gradle", text.as_str()),
        ];
        let out = run(&files);
        let d = one(&out, "build.gradle", "g:a");
        let parsed = d
            .constraint
            .as_ref()
            .filter(|c| c.parsed)
            .map(|c| c.raw.as_str());
        assert_eq!(parsed, want, "{expr}");
    }
}

/// What a script sets on the root project does not make it one that configures
/// others, of which only so many are read.
#[test]
fn many_projects_can_set_a_property_of_the_root() {
    let mut files = vec![("build.gradle".to_string(), "ext.v = '1'\n".to_string())];
    let mut settings = String::new();
    for i in 0..80 {
        settings += &format!("include 'p{i}'\n");
        files.push((
            format!("p{i}/build.gradle"),
            format!("{APP_ROW}rootProject.ext.set('v', '2')\n"),
        ));
    }
    files.push(("settings.gradle".to_string(), settings));
    let files: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, t)| (p.as_str(), t.as_str()))
        .collect();
    assert_eq!(said(&files, "p1/build.gradle"), strings(NO));
}

/// A property that a script sets on another project is one of that project.
#[test]
fn a_property_can_be_set_on_another_project() {
    let app = "dependencies {\n  implementation \"g:a:$v\"\n}\n";
    for (root, want) in [
        ("subprojects.each { it.ext.v = '1.7' }", Some("1.7 | 1.4")),
        (
            "subprojects.each { p -> p.ext.set('v', '1.7') }",
            Some("1.7 | 1.4"),
        ),
        ("project(':app').ext.v = '1.7'", Some("1.7")),
        ("project(':app').ext['v'] = '1.7'", Some("1.7")),
        ("tasks.withType(X) { it.ext.v = '1.7' }", Some("1.4")),
        // Of a task.
        ("tasks.all { it.ext.v = '1.7' }", Some("1.4")),
    ] {
        let files = [
            ("settings.gradle", "include 'app'\n"),
            ("gradle.properties", "v=1.4\n"),
            ("build.gradle", root),
            ("app/build.gradle", app),
        ];
        let out = run(&files);
        assert_eq!(raw(one(&out, "app/build.gradle", "g:a")), want, "{root}");
    }
    // It may be the project of the script itself, or not.
    for (set, want) in [
        ("allprojects.each { it.ext.v = '1.7' }", "1.7 | 1.4"),
        // It is another one.
        ("project(':app').ext.v = '1.7'", "1.4"),
    ] {
        let text = format!("{set}\ndependencies {{\n  api \"g:a:$v\"\n}}\n");
        let out = run(&[("gradle.properties", "v=1.4\n"), ("build.gradle", &text)]);
        assert_eq!(raw(one(&out, "build.gradle", "g:a")), Some(want), "{set}");
    }
}

/// Whose names a closure has goes by the call that gets it: one that runs it on
/// something gives it those, and one that only calls it leaves it those of the
/// script. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_closure_has_the_names_of_what_it_is_run_on() {
    let rule = FORCE_5.trim_end();
    let check = |ext: &str, block: String, app: &[&str], root: &[&str]| {
        let got = said_by_root(ext, &block, &[]);
        assert_eq!(
            (&got.0[..], &got.1[..]),
            (&strings(app)[..], &strings(root)[..]),
            "{ext}: {block}"
        );
    };
    let one = "project(':app')";
    for (call, app, root) in [
        // Run on the project.
        (format!("{one}.with"), YES, NO),
        (format!("{one}.tap"), YES, NO),
        (format!("{one}.identity"), YES, NO),
        ("gradle.rootProject".into(), NO, YES),
        ("gradle.allprojects".into(), YES, YES),
        ("subprojects { afterEvaluate".into(), YES, NO),
        // Called with it.
        (format!("{one}.afterEvaluate"), NO, YES),
        (format!("{one}.beforeEvaluate"), NO, MAYBE),
        ("afterEvaluate".into(), NO, YES),
        ("beforeEvaluate".into(), NO, MAYBE),
        ("gradle.projectsEvaluated".into(), NO, YES),
        ("gradle.afterProject".into(), NO, MAYBE),
        ("gradle.beforeProject".into(), NO, MAYBE),
        ("gradle.taskGraph.whenReady".into(), NO, MAYBE),
        (format!("{one}.each"), NO, MAYBE),
        ("subprojects.each".into(), NO, MAYBE),
        ("subprojects.collect".into(), NO, MAYBE),
        ("subprojects.every".into(), NO, MAYBE),
        ("subprojects*.afterEvaluate".into(), NO, YES),
        // Run on something that has no configurations.
        (format!("{one}.tasks.all"), NO, MAYBE),
        (format!("{one}.plugins.withId('java')"), NO, MAYBE),
        ("task pin(type: Copy)".into(), NO, MAYBE),
        ("task pin".into(), NO, YES),
        ("tasks.register('pin')".into(), NO, MAYBE),
        ("tasks.withType(Test)".into(), NO, MAYBE),
        (format!("{one}.java"), NO, YES),
        ("repositories".into(), NO, YES),
    ] {
        let end = if call.contains('{') { " } }" } else { " }" };
        check(".gradle", format!("{call} {{ {rule}{end}"), app, root);
        check(".gradle", format!("{call} {{ p -> {rule}{end}"), app, root);
    }
    for (block, app, root) in [
        (format!("{one}.afterEvaluate {{ it.{rule} }}"), YES, NO),
        (format!("{one}.afterEvaluate {{ p -> p.{rule} }}"), YES, NO),
        (format!("{one}.afterEvaluate({{ {rule} }})"), NO, YES),
        (format!("{one}.afterEvaluate {{ project.{rule} }}"), NO, YES),
        (
            format!("{one}.afterEvaluate {{ delegate.{rule} }}"),
            NO,
            YES,
        ),
        (format!("{one}.afterEvaluate {{ this.{rule} }}"), NO, YES),
        (format!("{one} {{ delegate.{rule} }}"), YES, NO),
        (format!("{one}.with {{ it.{rule} }}"), YES, NO),
        (format!("project(':app', {{ {rule} }})"), YES, NO),
        (format!("project(path: ':app').{rule}"), YES, NO),
        (
            format!("gradle.afterProject {{ p -> p.{rule} }}"),
            MAYBE,
            MAYBE,
        ),
        (
            format!("project(':lib').afterEvaluate {{ it.{rule} }}"),
            NO,
            NO,
        ),
        // Where there is no project below, nothing is run.
        (
            format!("project(':app').subprojects {{ rootProject.{rule} }}"),
            NO,
            NO,
        ),
        (format!("subprojects {{ rootProject.{rule} }}"), NO, YES),
        (
            format!("configure(subprojects.findAll {{ x }}) {{ rootProject.{rule} }}"),
            NO,
            MAYBE,
        ),
        (
            format!("subprojects {{ allprojects {{ {rule} }} }}"),
            YES,
            NO,
        ),
        // The filter is one of those above the ones that it is for.
        (
            format!(
                "subprojects.findAll {{ it.name == 'lib' }}.each {{ it.allprojects {{ {rule} }} }}"
            ),
            MAYBE,
            MAYBE,
        ),
        (format!("childProjects*.value*.with {{ {rule} }}"), YES, NO),
        (
            format!("project.findAll {{ x }}.each {{ it.{rule} }}"),
            MAYBE,
            MAYBE,
        ),
    ] {
        check(".gradle", block, app, root);
    }
    let one = "project(\":app\")";
    for (call, app, root) in [
        // In Kotlin it is `this` for what Gradle calls.
        (format!("{one}.afterEvaluate"), YES, NO),
        (format!("{one}.beforeEvaluate"), MAYBE, NO),
        ("gradle.afterProject".into(), MAYBE, MAYBE),
        ("gradle.projectsEvaluated".into(), NO, YES),
        (format!("{one}.run"), YES, NO),
        (format!("with({one})"), YES, NO),
        // And `it` for what Kotlin does.
        (format!("{one}.also"), NO, YES),
        (format!("{one}.let"), NO, YES),
        ("subprojects.forEach".into(), NO, MAYBE),
        ("subprojects.onEach".into(), NO, MAYBE),
        ("subprojects.map".into(), NO, MAYBE),
        // It asks each one until one says no.
        ("subprojects.all".into(), NO, MAYBE),
        ("repeat(1)".into(), NO, MAYBE),
        (format!("{one}.configure<JavaPluginExtension>"), NO, YES),
        (format!("{one}.plugins.withType<JavaPlugin>"), NO, MAYBE),
        ("tasks.withType<Test>().configureEach".into(), NO, MAYBE),
        (format!("{one}.apply"), NO, YES),
    ] {
        check(".gradle.kts", format!("{call} {{ {rule} }}"), app, root);
    }
    for (block, app, root) in [
        (format!("{one}.also {{ it.{rule} }}"), YES, NO),
        (format!("{one}.let {{ p -> p.{rule} }}"), YES, NO),
        (format!("{one}.afterEvaluate {{ this.{rule} }}"), YES, NO),
        (
            format!("subprojects.forEachIndexed {{ i, p -> p.{rule} }}"),
            MAYBE,
            NO,
        ),
    ] {
        check(".gradle.kts", block, app, root);
    }
    // The dependencies are those of the same project.
    let modules = |root: &str| {
        let files = [
            ("settings.gradle", "include 'app'\n"),
            ("build.gradle", root),
            ("app/build.gradle", ""),
        ];
        modules_with(&files, "g:c")
    };
    let dep = "dependencies { api 'g:c:1' }";
    assert_eq!(
        modules(&format!("project(':app').afterEvaluate {{ {dep} }}")),
        ["build.gradle"]
    );
    assert_eq!(
        modules(&format!("project(':app').afterEvaluate {{ it.{dep} }}")),
        ["app/build.gradle"]
    );
}

/// `whenObjectAdded` reaches only what is made later, which the configurations
/// of a plugin are not that is applied before. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_rule_for_what_is_added_leaves_out_what_is_there() {
    let added = "configurations.whenObjectAdded { resolutionStrategy.force 'g:a:1.5' }";
    for (before, want) in [
        ("plugins { id 'java' }", NO),
        ("plugins {\n  id 'java-library'\n}", NO),
        ("plugins { id 'x' version '1'\n id 'application' }", NO),
        ("apply plugin: 'java'", NO),
        ("project.version = '1'\napply(plugin: 'groovy')", NO),
        // It may come later, or not at all.
        ("", MAYBE),
        ("plugins { id 'java' apply false }", MAYBE),
        ("plugins { id 'x' }", MAYBE),
        ("if (x) { apply plugin: 'java' }", MAYBE),
        ("if (x) apply plugin: 'java'", MAYBE),
        ("subprojects { apply plugin: 'java' }", MAYBE),
        ("def s = 'java'", MAYBE),
    ] {
        let text = format!("{before}\n{added}\n{APP_ROW}");
        let got = said(&[("build.gradle", &text)], "build.gradle");
        assert_eq!(got, want, "{before}");
        let text = format!(
            "{before}\n{}\n{APP_ROW}",
            added.replace("{ res", "{ c -> c.res")
        );
        let got = said(&[("build.gradle", &text)], "build.gradle");
        assert_eq!(got, want, "{before}");
    }
    // The plugin comes after it.
    let text = format!("{added}\napply plugin: 'java'\n{APP_ROW}");
    assert_eq!(said(&[("build.gradle", &text)], "build.gradle"), MAYBE);
    // One that is made after it has the rule, or one of a plugin.
    let text = format!(
        "apply plugin: 'java'\n{added}\nconfigurations {{ mine }}\ndependencies {{\n  mine 'g:a:1.4'\n}}\n"
    );
    let mine = said(&[("build.gradle", &text)], "build.gradle");
    assert_eq!(mine, MAYBE);
    // The same in a block for others, each for itself.
    for (block, want) in [
        ("subprojects { apply plugin: 'java'\n RULE }", NO),
        ("apply plugin: 'java'\nsubprojects { RULE }", MAYBE),
        ("apply plugin: 'java'\nproject(':app').RULE", MAYBE),
        (
            "subprojects { apply plugin: 'java' }\nsubprojects { RULE }",
            MAYBE,
        ),
        ("subprojects { p -> apply plugin: 'java'\n p.RULE }", NO),
    ] {
        let got = said_by_root(".gradle", &block.replace("RULE", added), &[]);
        assert_eq!(got.0, want, "{block}");
    }
    let text = format!(
        "plugins {{ `java-library` }}\nconfigurations.whenObjectAdded {{ resolutionStrategy.force(\"g:a:1.5\") }}\n{}",
        APP_ROW
    );
    assert_eq!(said(&[("build.gradle.kts", &text)], "build.gradle.kts"), NO);
}

/// The projects below another one are found by its path, however it is named.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_block_can_be_for_the_projects_below_another() {
    let (root, app, tools, cli, deep) = (
        "build.gradle",
        "app/build.gradle",
        "tools/build.gradle",
        "tools/cli/build.gradle",
        "tools/cli/x/build.gradle",
    );
    let files = |at: &str, text: &str| -> Vec<(String, String)> {
        let of = |f: &&str| {
            let own = if **f == *at { text } else { "" };
            ((*f).to_string(), format!("{APP_ROW}{own}\n"))
        };
        let settings = "include 'app', 'tools', 'tools:cli', 'tools:cli:x'\n";
        let settings = ("settings.gradle".to_string(), settings.to_string());
        let scripts = [root, app, tools, cli, deep];
        std::iter::once(settings)
            .chain(scripts.iter().map(of))
            .collect()
    };
    for (at, call, want) in [
        (root, "project(':tools').subprojects", vec![cli, deep]),
        (root, "project('tools').subprojects", vec![cli, deep]),
        (
            root,
            "project(':tools').allprojects",
            vec![tools, cli, deep],
        ),
        (root, "project(':tools').project('cli')", vec![cli]),
        (
            root,
            "project(':tools').project('cli').subprojects",
            vec![deep],
        ),
        (root, "project(':tools:cli').allprojects", vec![cli, deep]),
        (root, "project(':tools:cli').parent", vec![tools]),
        (
            root,
            "project(':tools:cli').parent.allprojects",
            vec![tools, cli, deep],
        ),
        (root, "project(':tools').parent", vec![root]),
        (root, "project('tools').parent", vec![root]),
        (root, "project('tools').project(':app')", vec![app]),
        (root, "project(':app').subprojects", vec![]),
        (
            root,
            "def t = project(':tools')\nt.subprojects",
            vec![cli, deep],
        ),
        (
            root,
            "def t = project(':tools').project('cli')\nt.allprojects",
            vec![cli, deep],
        ),
        (
            root,
            "configure(project(':tools').subprojects)",
            vec![cli, deep],
        ),
        (
            root,
            "configure(project(':tools').childProjects.values())",
            vec![cli],
        ),
        (root, "childProjects.tools.subprojects", vec![cli, deep]),
        (root, "childProjects['app'].with", vec![app]),
        (
            root,
            "rootProject.childProjects.values()*.with",
            vec![app, tools],
        ),
        (
            root,
            "[project(':app'), project(':tools')]*.allprojects",
            vec![app, tools, cli, deep],
        ),
        (
            root,
            "allprojects { subprojects",
            vec![app, tools, cli, deep],
        ),
        (
            root,
            "subprojects { allprojects",
            vec![app, tools, cli, deep],
        ),
        (tools, "subprojects", vec![cli, deep]),
        (tools, "project('cli').subprojects", vec![deep]),
        (tools, "rootProject.project('app')", vec![app]),
        (tools, "project(':app').parent", vec![root]),
        (
            tools,
            "rootProject.subprojects",
            vec![app, tools, cli, deep],
        ),
        (
            cli,
            "project(':tools').childProjects.values().each { it.with",
            vec![cli],
        ),
    ] {
        let end = if call.contains('{') { " } }" } else { " }" };
        // The rows, and what a rule there is for.
        let dep = format!("{call} {{ dependencies {{ api 'g:c:1' }}{end}");
        let all = files(at, &dep);
        let all: Vec<(&str, &str)> = all.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        let mut sorted = want.clone();
        sorted.sort_unstable();
        // One that is for nobody stays where it is.
        let rows = modules_with(&all, "g:c");
        let expected = if want.is_empty() { vec![at] } else { sorted };
        assert_eq!(rows, expected, "{at}: {call}");
        let all = files(at, &format!("{call} {{ {}{end}", FORCE_5.trim_end()));
        let all: Vec<(&str, &str)> = all.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        for script in [root, app, tools, cli, deep] {
            let has = !said(&all, script).is_empty();
            assert_eq!(has, want.contains(&script), "{at}: {call}: {script}");
        }
    }
    // Those further below are not among those right below.
    for (call, one, two) in [
        ("childProjects.each { n, p -> p.", MAYBE, NO),
        ("childProjects.each { p -> p.value.", MAYBE, NO),
        ("childProjects.each { it.value.", MAYBE, NO),
        ("subprojects { subprojects { ", MAYBE, MAYBE),
        (
            "childProjects.values().each { it.subprojects { ",
            MAYBE,
            MAYBE,
        ),
    ] {
        let end = if call.matches('{').count() > 1 {
            " } }"
        } else {
            " }"
        };
        let all = files(tools, &format!("{call}{}{end}", FORCE_5.trim_end()));
        let all: Vec<(&str, &str)> = all.iter().map(|(p, t)| (&p[..], &t[..])).collect();
        let got = (said(&all, cli), said(&all, deep));
        assert_eq!(got, (strings(one), strings(two)), "{call}");
        assert_eq!(said(&all, tools), NO, "{call}");
    }
    let names = "for ((n, p) in childProjects) { p.dependencies { \"api\"(\"g:c:1\") } }";
    let kotlin = [
        ("settings.gradle.kts", "include(\"app\")\n"),
        ("build.gradle.kts", names),
        ("app/build.gradle.kts", ""),
    ];
    assert_eq!(modules_with(&kotlin, "g:c"), ["app/build.gradle.kts"]);
}

/// A rule whose receiver is not read may hold for any project: it never goes
/// away, and is never taken for one of the script itself. By Gradle 7.6, 8.14
/// and 9.2.
#[test]
fn a_rule_with_a_receiver_that_is_not_read_is_open() {
    let f = "resolutionStrategy.force('g:a:1.5')";
    let rule = FORCE_5.trim_end();
    let any = (MAYBE, MAYBE);
    for (block, (app, root)) in [
        // Kept, and handed to something.
        (format!("def pins = {{ {rule} }}\nsubprojects pins"), any),
        (format!("def pins = {{ {rule} }}\nsubprojects(pins)"), any),
        (
            format!("def pins = {{ {rule} }}\nconfigure(project(':app'), pins)"),
            any,
        ),
        (
            format!("def pins = {{ {rule} }}\nproject(':app').with(pins)"),
            any,
        ),
        (
            format!("def pins = {{ {rule} }}\npins.delegate = x\npins()"),
            any,
        ),
        (
            format!("Closure pins = {{ {rule} }}\nsubprojects(pins)"),
            any,
        ),
        (format!("ext.pins = {{ {rule} }}\nsubprojects pins"), any),
        (
            format!("def pins = {{ {f} }}\nsubprojects {{ configurations.all(pins) }}"),
            any,
        ),
        (
            format!("def pins = {{ it.{f} }}\nsubprojects {{ configurations.all(pins) }}"),
            any,
        ),
        (
            format!("Action<Configuration> a = {{ it.{f} }}\nconfigurations.all(a)"),
            any,
        ),
        (format!("def pins(c) {{ c.{f} }}"), any),
        (
            format!(
                "subprojects(new Action<Project>() {{ void execute(Project p) {{ p.{rule} }} }})"
            ),
            any,
        ),
        (
            format!("class P {{ void apply(Project p) {{ p.{rule} }} }}"),
            any,
        ),
        (
            format!("class P {{ void apply(project) {{ project.{rule} }} }}"),
            any,
        ),
        (format!("subprojects({{ {rule} }} as Action<Project>)"), any),
        (
            format!("class P {{ void apply(p) {{ this.{rule} }} }}"),
            any,
        ),
        // A name that the script gives a meaning of its own.
        (format!("def java(c) {{ c() }}\njava {{ {rule} }}"), any),
        (format!("def run(c) {{ c() }}\nrun {{ {rule} }}"), any),
        // One that is only called has the names around it.
        (format!("def pins = {{ {rule} }}\npins()"), (NO, MAYBE)),
        (format!("def pins() {{ {rule} }}\npins()"), (NO, MAYBE)),
        // The script does not say what it is.
        (format!("x.{f}"), any),
        ("x.force('g:a:1.5')".into(), any),
        (format!("x.y(z).{f}"), any),
        (format!("x {{ {rule} }}"), any),
        (format!("x.y {{ {rule} }}"), any),
        (format!("x.each {{ it.{f} }}"), any),
        (format!("project(':app').x {{ {rule} }}"), any),
        (
            format!("subprojects.collect {{ it.configurations }}.each {{ it.all {{ {f} }} }}"),
            any,
        ),
        // Known to be no strategy, or that of a copy which nothing has.
        ("tasks.x.force('g:a:1.5')".into(), (NO, NO)),
        (format!("configurations.api.copyRecursive().{f}"), (NO, NO)),
        (
            format!("def c = configurations.detachedConfiguration(x)\nc.{f}"),
            (NO, NO),
        ),
        // A closure of Java's form.
        (
            format!("configurations.all (Configuration c) -> {{ c.{f} }}"),
            (NO, YES),
        ),
        (format!("configurations.all((c) -> {{ c.{f} }})"), (NO, YES)),
        (
            format!("configurations.all((Configuration c) -> {{ {f} }})"),
            (NO, YES),
        ),
        (
            format!("subprojects((Project p) -> {{ p.{rule} }})"),
            (YES, NO),
        ),
        (format!("configurations*.with {{ {f} }}"), (NO, MAYBE)),
        (
            format!("subprojects {{ p -> p.configurations*.with {{ it.{f} }} }}"),
            (MAYBE, NO),
        ),
        (
            format!("configurations.withType(Configuration) {{ {f} }}"),
            (NO, YES),
        ),
        (
            format!("configurations.withType(Configuration).all {{ {f} }}"),
            (NO, YES),
        ),
        (
            format!("configurations.withType(Mine) {{ {f} }}"),
            (NO, MAYBE),
        ),
    ] {
        let got = said_by_root(".gradle", &block, &[]);
        assert_eq!(got, (strings(app), strings(root)), "{block}");
    }
    let f = "resolutionStrategy.force(\"g:a:1.5\")";
    for (block, (app, root)) in [
        (format!("fun Configuration.pin() {{ {f} }}"), any),
        (format!("fun Configuration.pin() = {f}"), any),
        (format!("fun Project.pin() = {rule}"), any),
        (
            format!("fun ConfigurationContainer.pin() {{ all {{ {f} }} }}"),
            any,
        ),
        (
            "fun ResolutionStrategy.pin() { force(\"g:a:1.5\") }".into(),
            any,
        ),
        (format!("val a = Action<Configuration> {{ {f} }}"), any),
        (
            format!("val a = Action<Project> {{ {rule} }}\nsubprojects(a)"),
            any,
        ),
        (
            format!("val a: Project.() -> Unit = {{ {rule} }}\nsubprojects(a)"),
            any,
        ),
        (
            format!(
                "subprojects(object : Action<Project> {{ override fun execute(p: Project) {{ p.{rule} }} }})"
            ),
            any,
        ),
        (format!("fun pin() {{ {rule} }}"), (NO, MAYBE)),
        (format!("fun pin() = {rule}"), (NO, MAYBE)),
        (
            format!(
                "subprojects.forEach {{ p -> p.configurations.withType<Configuration> {{ {f} }} }}"
            ),
            (MAYBE, NO),
        ),
        (
            format!("subprojects {{ configurations.withType<Configuration> {{ {f} }} }}"),
            (YES, NO),
        ),
        (
            format!("configurations.withType<Configuration>().configureEach {{ {f} }}"),
            (NO, YES),
        ),
        (
            format!("configurations.withType(Configuration::class.java) {{ {f} }}"),
            (NO, YES),
        ),
    ] {
        let got = said_by_root(".gradle.kts", &block, &[]);
        assert_eq!(got, (strings(app), strings(root)), "{block}");
    }
    // A script that is applied to another project is one of that.
    let pins = [("pins.gradle", FORCE_5)];
    for (block, (app, root)) in [
        ("apply from: 'pins.gradle', to: project(':app')", (YES, NO)),
        ("apply from: 'pins.gradle', to: project(':lib')", (NO, NO)),
        ("apply(to: project(':app'), from: 'pins.gradle')", (YES, NO)),
        ("apply from: 'pins.gradle', to: x", any),
        ("apply { from 'pins.gradle'\n to x }", any),
        ("apply from: 'pins.gradle'", (NO, YES)),
        ("x.apply from: \"$rootDir/pins.gradle\"", any),
        ("x.apply(y)", (NO, NO)),
    ] {
        let got = said_by_root(".gradle", block, &pins);
        assert_eq!(got, (strings(app), strings(root)), "{block}");
    }
    // Neither is a dependency there surely one of the script.
    let text = format!("{APP_ROW}x {{ dependencies {{ api 'g:a:1.7' }} }}\n");
    assert_eq!(
        said(&[("build.gradle", &text)], "build.gradle"),
        ["1.4 ? 1.7"]
    );
}

/// A rule behind an operator, a branch or a `return` may not be run. By Gradle
/// 7.6, 8.14 and 9.2.
#[test]
fn a_rule_behind_a_condition_is_open() {
    let f = "it.resolutionStrategy.force('g:a:1.5')";
    for (body, want) in [
        (format!("it.name == 'x' && {f}"), MAYBE),
        (format!("it.name == 'x' &&\n {f}"), MAYBE),
        (format!("it.name == 'x' || {f}"), MAYBE),
        (format!("it.name == 'x' ?: {f}"), MAYBE),
        (format!("it.name == 'x' ? {f} : null"), MAYBE),
        (format!("it.name == 'x' ? null : {f}"), MAYBE),
        (format!("(it.name == 'x') && ({f})"), MAYBE),
        (format!("def r = it.name == 'x' && {f}"), MAYBE),
        (format!("println(it.name == 'x' && {f})"), MAYBE),
        (format!("it.name == 'x' && println({f})"), MAYBE),
        (format!("it.name.with {{ n -> n == 'x' && {f} }}"), MAYBE),
        (format!("if (it.name == 'x') {f}"), MAYBE),
        (format!("if (it.name == 'x') {{ }} else {f}"), MAYBE),
        (format!("if (it.name == 'x') return; {f}"), MAYBE),
        (format!("if (it.name == 'x') {{ return }}\n {f}"), MAYBE),
        (
            format!("if (it.name == 'x') {{ println(1)\n return }}\n {f}"),
            MAYBE,
        ),
        (format!("if (it.name == 'x') return null\n {f}"), MAYBE),
        (format!("switch (it.name) {{ case 'x': {f} }}"), MAYBE),
        (format!("while (it.name == 'x') {{ {f} }}"), MAYBE),
        (format!("x.find()?.with {{ y -> {f} }}"), MAYBE),
        // It is run in any case.
        (format!("return {f}"), YES),
        (format!("println({f})"), YES),
        (format!("[{f}]"), YES),
        ("it?.resolutionStrategy.force('g:a:1.5')".into(), YES),
        (format!("def r = x && y\n {f}"), YES),
        (format!("def r = x ? 1 : 2; {f}"), YES),
        (format!("println(x && y); {f}"), YES),
        (format!("{f} && x"), YES),
        (format!("try {{ {f} }} catch (e) {{ }}"), YES),
        (format!("synchronized (it) {{ {f} }}"), YES),
    ] {
        let text = format!("{APP_ROW}configurations.all {{ {body} }}\n");
        assert_eq!(
            said(&[("build.gradle", &text)], "build.gradle"),
            want,
            "{body}"
        );
    }
    let f = "resolutionStrategy.force(\"g:a:1.5\")";
    for (body, want) in [
        (format!("if (name == \"x\") {f}"), MAYBE),
        (format!("if (name == \"x\") return@all\n {f}"), MAYBE),
        (format!("when (name) {{ \"x\" -> {f} }}"), MAYBE),
        (format!("when (name) {{ \"x\" -> {{ {f} }} }}"), MAYBE),
        (format!("name == \"x\" && {f}.let {{ true }}"), MAYBE),
        (
            format!("name.takeIf {{ it == \"x\" }}?.let {{ {f} }}"),
            MAYBE,
        ),
        (format!("takeIf {{ it.name == \"x\" }}?.{f}"), MAYBE),
        (format!("this.find()?.{f}"), &["1.4 ? force=1.5 & force=?"]),
        (format!("name.let {{ {f} }}"), YES),
        (format!("val x: String? = null\n {f}"), YES),
        (format!("run {{ {f} }}"), YES),
    ] {
        let text = format!("{APP_ROW}configurations.all {{ {body} }}\n");
        let got = said(&[("build.gradle.kts", &text)], "build.gradle.kts");
        assert_eq!(got, want, "{body}");
    }
    // What is looked for may not be there.
    let one = "findByName('compileClasspath')";
    for (dot, want) in [
        (".", &["1.4 & force=1.5 ? ", "1.4 ? "][..]),
        ("?.", &["1.4 ? force=1.5", "1.4 ? "]),
    ] {
        let text =
            format!("{APP_ROW}configurations.{one}{dot}resolutionStrategy.force('g:a:1.5')\n");
        assert_eq!(
            said(&[("build.gradle", &text)], "build.gradle"),
            want,
            "{dot}"
        );
    }
    let rule = FORCE_5.trim_end();
    for (text, want) in [
        (format!("x && {rule}"), MAYBE),
        (format!("return\n{rule}"), MAYBE),
        (format!("if (x) return\n{rule}"), MAYBE),
        (format!("def r = {rule}"), YES),
    ] {
        let text = format!("{APP_ROW}{text}\n");
        assert_eq!(
            said(&[("build.gradle", &text)], "build.gradle"),
            want,
            "{text}"
        );
    }
}

/// Which classpath `debugCompileClasspath` of an Android project stands for is
/// not known. One of a source set that the script makes is its own.
#[test]
fn a_rule_for_a_classpath_that_a_plugin_makes_is_open() {
    let f = "resolutionStrategy.force 'g:a:1.5'";
    let one = &["1.4 & force=1.5 ? ", "1.4 ? "][..];
    for (rule, want) in [
        (
            format!("configurations.debugCompileClasspath {{ {f} }}"),
            MAYBE,
        ),
        (
            format!("configurations {{ debugCompileClasspath {{ {f} }} }}"),
            MAYBE,
        ),
        (format!("configurations.releaseRuntimeClasspath.{f}"), MAYBE),
        (
            format!("configurations.named('debugUnitTestRuntimeClasspath') {{ {f} }}"),
            MAYBE,
        ),
        (format!("configurations.compileClasspath {{ {f} }}"), one),
        (
            format!("sourceSets {{ it }}\nconfigurations.itCompileClasspath {{ {f} }}"),
            NO,
        ),
        (
            format!("configurations {{ myClasspath }}\nconfigurations.myClasspath {{ {f} }}"),
            NO,
        ),
        (format!("configurations.debugImplementation {{ {f} }}"), NO),
        (format!("configurations.ktlint {{ {f} }}"), NO),
    ] {
        let text = format!("{rule}\n{APP_ROW}");
        let got = said(&[("build.gradle", &text)], "build.gradle");
        assert_eq!(got, want, "{rule}");
    }
}

/// A rule that is not followed and names its packages leaves the others alone.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_rule_that_is_not_followed_is_for_the_packages_it_names() {
    let any = &["1.4 ? force=?"][..];
    // What the settings put in the place of a package of an included build.
    for (settings, want) in [
        (
            "includeBuild('x') { dependencySubstitution { substitute module('g:a') using project(':') } }",
            any,
        ),
        (
            "includeBuild('x') { dependencySubstitution { substitute module('g:b') using project(':') } }",
            NO,
        ),
        (
            "includeBuild('x') { it.dependencySubstitution { substitute(module('g:b')).with(project(':')) } }",
            NO,
        ),
        (
            "includeBuild('x') { b -> b.dependencySubstitution { substitute(module('g:a')).with(project(':')) } }",
            any,
        ),
        (
            "includeBuild('x') { dependencySubstitution { substitute module('g:b') using module('g:a:1.7') } }",
            any,
        ),
        (
            "includeBuild('x') { dependencySubstitution { substitute module(\"g:$y\") using project(':') } }",
            any,
        ),
        (
            "includeBuild('x') { dependencySubstitution { y.each { substitute module(it) using project(':') } } }",
            any,
        ),
        ("includeBuild('x')", NO),
        // The dependencies that settings give a project.
        ("gradle.rootProject { dependencies { api 'g:b:1.7' } }", NO),
        ("gradle.rootProject { dependencies { api 'g:a:1.7' } }", any),
        ("gradle.rootProject { dependencies { api y } }", any),
        (
            "gradle.rootProject { dependencies.add('api', 'g:b:1.7') }",
            NO,
        ),
        (
            "gradle.rootProject { dependencies { constraints { api 'g:b:1.7' } } }",
            NO,
        ),
    ] {
        let settings = format!("{settings}\n");
        let files = [
            ("settings.gradle", settings.as_str()),
            ("build.gradle", APP_ROW),
        ];
        assert_eq!(said(&files, "build.gradle"), want, "{settings}");
    }
    let all = |rule: &str| format!("configurations.all {{ resolutionStrategy.{rule} }}");
    let each = |body: &str| all(&format!("eachDependency {{ d ->\n {body}\n }}"));
    for (rule, want) in [
        (
            all("dependencySubstitution { substitute module('g:b') using module('g:c:1') }"),
            NO,
        ),
        (
            all("dependencySubstitution { substitute module('g:a') using module('g:c:1') }"),
            any,
        ),
        (
            all("dependencySubstitution { substitute module('g:b') using module('g:a:1') }"),
            any,
        ),
        (
            all("dependencySubstitution.substitute(module('g:b')).using(project(':x'))"),
            NO,
        ),
        (
            all("dependencySubstitution { all { d -> d.useTarget('g:b:1') } }"),
            any,
        ),
        (all("dependencySubstitution { add(it) }"), any),
        (
            all(
                "dependencySubstitution { substitute module('g:b') using module('g:c:1')\n add(it) }",
            ),
            any,
        ),
        (
            all("dependencySubstitution { substitute y using module('g:b:1') }"),
            any,
        ),
        (
            all("componentSelection { withModule('g:b') { reject('x') } }"),
            NO,
        ),
        (
            all("componentSelection { withModule('g:a') { reject('x') } }"),
            any,
        ),
        (all("componentSelection { all { reject('x') } }"), any),
        (all("failOnVersionConflict()"), any),
        (all("force \"g:b:$y\""), NO),
        (all("force \"h:$y:1\""), NO),
        (all("force \"g:$y:1\""), any),
        (all("force \"$y:b:1\""), any),
        (all("force y"), any),
        // Conditions that are not followed, and all ask for a package.
        (
            each("if (d.requested.group == 'h' || d.requested.name == 'b') { d.useVersion y }"),
            NO,
        ),
        (
            each("if (d.requested.group == 'h' || d.requested.name == 'a') { d.useVersion y }"),
            any,
        ),
        (
            each("if (d.requested.group == 'h' || y) { d.useVersion '1.5' }"),
            any,
        ),
        (
            each("if (d.requested.group == 'h') { if (y) { d.useVersion '1.5' } }"),
            NO,
        ),
        (
            each("if (d.requested.group == 'g') { if (y) { d.useVersion '1.5' } }"),
            any,
        ),
        (
            each("if (d.requested.group.startsWith('h.')) { d.useVersion '1.5' }"),
            NO,
        ),
        (
            each("if (d.requested.group.startsWith('g')) { d.useVersion y }"),
            any,
        ),
        (
            each("if (!d.requested.group.startsWith('h')) { d.useVersion y }"),
            any,
        ),
        (
            each("if (d.requested.group in ['h', 'i']) { d.useVersion '1.5' }"),
            NO,
        ),
        (
            each("if (d.requested.group in ['h', 'g']) { d.useVersion y }"),
            any,
        ),
        (
            each("if (d.requested.group in y) { d.useVersion '1.5' }"),
            any,
        ),
        (
            each("if (d.requested.name == 'b') { d.useTarget 'g:c:1.5' }"),
            NO,
        ),
        (
            each("if (d.requested.name == 'b') { d.useTarget 'g:a:1.5' }"),
            any,
        ),
        (each("if (d.requested.name == 'b') { d.useTarget y }"), any),
        (
            all(
                "dependencySubstitution { all { d -> def m = (X) d.requested\n if (m.group == 'h' && y) { d.useTarget(project(':x')) } } }",
            ),
            NO,
        ),
        (
            all(
                "dependencySubstitution { all { d -> def m = (X) d.requested\n if (m.group == 'g' && y) { d.useTarget(project(':x')) } } }",
            ),
            any,
        ),
        (
            all(
                "dependencySubstitution { all { d -> if (y.group == 'h') { d.useTarget(project(':x')) } } }",
            ),
            any,
        ),
        (
            each("if (d.requested.group == 'h') { d.useVersion y } else { d.useVersion z }"),
            any,
        ),
        (
            each(
                "if (d.requested.group == 'h' && y || d.requested.group == 'i') { d.useVersion '1' }",
            ),
            NO,
        ),
        // What is added to a configuration.
        (
            "configurations.api.dependencies.add(project.dependencies.create('g:b:1'))".into(),
            NO,
        ),
        (
            "configurations.api.dependencies.add(dependencies.create('g:a:1'))".into(),
            any,
        ),
        (
            "configurations.api.dependencies.add(dependencies.create(\"g:$y\"))".into(),
            any,
        ),
        (
            "configurations.api.dependencies.add(y('g:b:1'))".into(),
            any,
        ),
        // For which project is not known, and for which package is.
        (
            "x.configurations.all { resolutionStrategy.force 'g:b:1.5' }".into(),
            NO,
        ),
        ("x.dependencies { api 'g:b:1.5' }".into(), NO),
    ] {
        let text = format!("{APP_ROW}{rule}\n");
        let mut got = said(&[("build.gradle", &text)], "build.gradle");
        // Whether it surely puts one there that is not known makes no matter.
        if got == ["1.4 & force=? ? "] {
            got = strings(any);
        }
        assert_eq!(got, want, "{rule}");
    }
}

/// `startsWith` asks for each group that starts so.
#[test]
fn a_rule_for_groups_that_start_so_is_for_each_of_them() {
    for (start, open) in [
        ("org.", true),
        ("org.x", true),
        ("org.y", false),
        ("x", false),
    ] {
        let text = format!(
            "dependencies {{\n  api 'org.x:a:1.4'\n}}\nconfigurations.all {{ resolutionStrategy.eachDependency {{ d ->\n if (d.requested.group.startsWith('{start}')) {{ d.useVersion y }}\n }} }}\n"
        );
        let out = run(&[("build.gradle", &text)]);
        assert_eq!(
            !out.together.is_empty(),
            open,
            "{start}: {:?}",
            out.together
        );
    }
}

/// The `dependencies` of a task are files, and none of its calls declares one.
#[test]
fn the_dependencies_of_a_task_are_no_rows() {
    for block in [
        "tasks.register('t', T) { dependencies.from(configurations.x) }",
        "tasks.register('t', T) { dependencies.from('g:c:1') }",
        "task t(type: T) { dependencies.setFrom('g:c:1') }",
        "t.dependencies.from('g:c:1')",
        "dependencies.each { println 'g:c:1' }",
        "dependencies.contains('g:c:1')",
    ] {
        let out = run(&[("build.gradle", block)]);
        assert!(
            out.dependencies.is_empty(),
            "{block}: {:#?}",
            out.dependencies
        );
    }
    let out = run(&[("build.gradle", "dependencies.api('g:c:1')")]);
    assert_eq!(deps(&out, "build.gradle", "g:c").len(), 1);
}

/// A script or a plugin that a project gets from another one can configure
/// others too. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn what_a_script_configures_goes_by_the_project_that_gets_it() {
    let block = |body: &str| format!("project(':lib') {{ {body} }}\n");
    let conv = "buildSrc/src/main/groovy/my.conv.gradle";
    for apply in [
        "project(':app') { apply from: \"$rootDir/pins.gradle\" }\n",
        "project(':app') { apply plugin: 'my.conv' }\n",
        "subprojects { apply plugin: 'my.conv' }\n",
    ] {
        let pins = block(FORCE_5.trim_end());
        let files = [
            ("settings.gradle", "include 'app', 'lib'\n"),
            ("build.gradle", apply),
            ("app/build.gradle", APP_ROW),
            ("lib/build.gradle", APP_ROW),
            ("pins.gradle", pins.as_str()),
            (conv, pins.as_str()),
        ];
        assert_eq!(said(&files, "lib/build.gradle"), YES, "{apply}");
        assert_eq!(said(&files, "app/build.gradle"), NO, "{apply}");
    }
    let rows = |deps: &str, apply: &str| {
        let files = [
            ("settings.gradle", "include 'app', 'lib', 'app:x'\n"),
            ("build.gradle", apply),
            ("app/build.gradle", ""),
            ("app/x/build.gradle", ""),
            ("lib/build.gradle", ""),
            (conv, deps),
        ];
        modules_with(&files, "g:c")
    };
    let dep = "dependencies { api 'g:c:1' }";
    let every = "subprojects { apply plugin: 'my.conv' }\n";
    assert_eq!(rows(&block(dep), every), ["lib/build.gradle"]);
    assert_eq!(
        rows(&format!("childProjects.each {{ n, p -> p.{dep} }}"), every),
        ["app/x/build.gradle"]
    );
    // It is for nobody.
    assert_eq!(
        rows(
            &format!("subprojects {{ {dep} }}"),
            "project(':lib') { apply plugin: 'my.conv' }\n"
        ),
        ["lib/build.gradle"]
    );
}

/// What `rule` says of `g:a`, called in the closure of `eachDependency`.
fn said_by_each(ext: &str, body: &str) -> Vec<String> {
    let file = format!("build{ext}");
    let text = format!(
        "{APP_ROW}configurations.all {{ resolutionStrategy.eachDependency {{\n {body}\n }} }}\n"
    );
    said(&[(&file, &text)], &file)
}

const ANY: &[&str] = &["1.4 ? force=?"];
const ANY_SURELY: &[&str] = &["1.4 & force=? ? "];

/// Each branch of a condition counts for the packages that come to it, and an
/// early `return` for all that follows. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn every_branch_of_a_rule_counts_for_what_comes_to_it() {
    let three = &["1.4 & force=1.3 ? "][..];
    for (body, want) in [
        (
            r#"if (requested.group == "h") useVersion(v) else useVersion("1.3")"#,
            three,
        ),
        (
            r#"if (requested.group == "h") { useVersion(v) } else useVersion("1.3")"#,
            three,
        ),
        (
            "if (requested.group == \"h\") { useVersion(v) }\n else { useVersion(\"1.3\") }",
            three,
        ),
        (
            r#"if (requested.group == "g") useVersion("1.3") else useVersion(v)"#,
            three,
        ),
        (
            r#"if (requested.group == "h") useVersion(v) else if (pins[requested.name] != null) useVersion("1.3")"#,
            ANY,
        ),
        (
            r#"if (requested.group == "h") useVersion(v) else if (requested.name == "a") useVersion("1.3")"#,
            three,
        ),
        (
            r#"if (requested.group == "h") useVersion(v) else if (requested.name == "b") useVersion("1.3")"#,
            NO,
        ),
        (
            "if (requested.group == \"h\") return\n useVersion(\"1.3\")",
            three,
        ),
        (
            "if (requested.group == \"g\") return\n useVersion(\"1.3\")",
            NO,
        ),
        (
            "if (requested.group == \"h\") { useVersion(v)\n return }\n useVersion(\"1.3\")",
            three,
        ),
        ("if (x) return\n useVersion(\"1.3\")", ANY),
        // The last one that is run counts.
        (
            "useVersion(\"1.6\")\n if (requested.name == \"a\") useVersion(\"1.3\")",
            three,
        ),
        (
            "useVersion(\"1.3\")\n if (requested.name == \"b\") useVersion(\"1.6\")",
            three,
        ),
        // What is refused is no version at all.
        (
            r#"if (requested.group == "g") throw GradleException("x")"#,
            ANY,
        ),
        (
            r#"if (requested.group == "h") throw GradleException("x")"#,
            NO,
        ),
    ] {
        for ext in [".gradle", ".gradle.kts"] {
            let body = match ext {
                ".gradle" => body.replace("throw ", "throw new "),
                _ => body.replace("return\n", "return@eachDependency\n"),
            };
            assert_eq!(said_by_each(ext, &body), want, "{ext}: {body}");
        }
    }
    for (body, want) in [
        (
            "when (requested.group) { \"h\" -> useVersion(v)\n else -> useVersion(\"1.3\") }",
            three,
        ),
        (
            "when (requested.group) { \"h\", \"g\" -> useVersion(\"1.3\") }",
            three,
        ),
        (
            "when (requested.group) { \"h\" -> useVersion(\"1.3\") }",
            NO,
        ),
        ("when { x -> useVersion(\"1.3\") }", ANY),
    ] {
        assert_eq!(said_by_each(".gradle.kts", body), want, "{body}");
    }
    for (body, want) in [
        (
            "requested.group == 'h' ? useVersion(v) : useVersion('1.3')",
            ANY,
        ),
        ("useVersion(requested.group == 'h' ? v : '1.3')", ANY_SURELY),
        (
            "switch (requested.group) { case 'h': useVersion(v); break; default: useVersion('1.3') }",
            ANY,
        ),
    ] {
        assert_eq!(said_by_each(".gradle", body), want, "{body}");
    }
}

/// A rule names its packages only where all of its closure is read: whatever
/// else is called, with what is asked for or without, can do anything.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_call_that_is_not_known_takes_all_from_a_rule() {
    let own = "if (requested.group == 'h') useVersion('1.5')";
    for more in [
        "pin(it)",
        "pin it",
        "pin()",
        "it.with { useVersion('1.3') }",
        "[1].each { useVersion('1.3') }",
        "['1.3'].each(it.&useVersion)",
        "def d = it",
        "def requested = pin(it)",
        "x = it",
        "println(pin(it))",
        "println \"${pin(it)}\"",
        "if (pin(it)) { }",
        "if (it.requested.group == 'h' && pin(it)) useVersion('1.5')",
        "try { useVersion('1.3') } finally { }",
        "0.times { useVersion('1.3') }",
        "synchronized (it) { useVersion('1.3') }",
        "it.\"useVersion\"('1.3')",
        "assert pin(it)",
    ] {
        for body in [format!("{own}\n {more}"), format!("{more}\n {own}")] {
            assert_eq!(said_by_each(".gradle", &body), ANY, "{body}");
        }
    }
    for more in [
        "println 'x'",
        "println it",
        "logger.info('x')",
        "def v = '1.5'",
        "def r = requested",
    ] {
        assert_eq!(
            said_by_each(".gradle", &format!("{own}\n {more}")),
            NO,
            "{more}"
        );
    }
    let named = "substitute module('g:b') using module('g:c:1.5')";
    for (more, want) in [
        ("pin it", ANY),
        ("pin(it)", ANY),
        ("pin()", ANY),
        ("all { d -> println 'x'; pin(d) }", ANY),
        ("all { d -> pin(d) }", ANY),
        ("all { DependencyResolveDetails d -> println 'x' }", ANY),
        (
            "all { d -> if (d.requested.group == 'h') { d.useTarget('h:b:1') } }",
            NO,
        ),
        (
            "all { d -> if (d.requested.group == 'h') { d.useTarget('g:a:1') } }",
            ANY,
        ),
        ("all { DependencySubstitution d -> println 'x' }", NO),
        ("substitute module('h:b') with project(':x')", NO),
        ("substitute module(x) using module('h:b:1')", ANY),
        ("substitute module('h:b') using module(x)", ANY),
        (
            "substitute(module('h:b')).using(variant(project(':x')) { pin(it) })",
            ANY,
        ),
        ("[1].each { }", ANY),
    ] {
        for body in [format!("{named}\n {more}"), format!("{more}\n {named}")] {
            let text = format!(
                "{APP_ROW}configurations.all {{ resolutionStrategy.dependencySubstitution {{\n {body}\n }} }}\n"
            );
            let got = said(&[("build.gradle", &text)], "build.gradle");
            assert_eq!(got, want, "{body}");
        }
    }
    for (body, want) in [
        (
            "withModule('g:b') { if (it.candidate.version == '1.5') it.reject('x') }",
            NO,
        ),
        ("withModule('g:b') { pin(it) }", ANY),
        ("withModule('g:a') { it.reject('x') }", ANY),
        ("all { if (it.candidate.group == 'h') it.reject('x') }", NO),
        (
            "all { if (it.candidate.module == 'a') it.reject('x') }",
            ANY,
        ),
        (
            "all { if (it.candidate.version ==~ /x/) it.reject('x') }",
            ANY,
        ),
        (
            "rules -> rules.all { s -> if (s.candidate.group == 'h') s.reject('x') }",
            NO,
        ),
    ] {
        let text = format!(
            "{APP_ROW}configurations.all {{ resolutionStrategy.componentSelection {{ {body} }} }}\n"
        );
        let got = said(&[("build.gradle", &text)], "build.gradle");
        assert_eq!(got, want, "{body}");
    }
}

/// So does one with the configuration or its strategy, for that configuration.
#[test]
fn a_call_with_a_configuration_can_say_anything_of_it() {
    let maybe = &["1.4 & force=1.5 ? force=?"][..];
    let f = "resolutionStrategy.force('g:a:1.5')";
    for (rule, want) in [
        (format!("configurations.all {{ {f}\n pin(it) }}"), maybe),
        (format!("configurations.all {{ {f}\n pin it }}"), maybe),
        (format!("configurations.all {{ {f}\n pin() }}"), maybe),
        (format!("configurations.all {{ c -> c.{f}\n X.pin(c) }}"), maybe),
        (format!("configurations.all {{ c -> c.{f}\n c.pin() }}"), maybe),
        ("configurations.all { resolutionStrategy { force('g:a:1.5')\n pin(delegate) } }".into(), maybe),
        ("configurations.all { resolutionStrategy { force('g:a:1.5')\n preferProjectModules() } }".into(), maybe),
        (format!("configurations.all {{ {f}\n exclude group: 'x'\n transitive = false\n description 'x' }}"), YES),
        (format!("configurations.all {{ {f}\n println it }}"), YES),
        (format!("configurations.all {{ if (it.isDeprecated()) {{ }}\n {f} }}"), YES),
        // It is one for one classpath, and of a list of files.
        ("configurations.compileClasspath { pin(it) }".into(), &["1.4 ? ", "1.4 ? force=?"]),
        ("configurations.compileClasspath.filter { it.exists() }.collect { pin(it) }".into(), NO),
        // The rules by which a task looks for updates are its own.
        ("dependencyUpdates { resolutionStrategy { componentSelection { all { pin(it) } } } }".into(), NO),
        ("tasks.named('dependencyUpdates') { resolutionStrategy { force(x) } }".into(), NO),
        // Handed on, or not one text after the other.
        ("configurations.all { resolutionStrategy { force(*x) } }".into(), ANY),
        ("configurations.all { x.each(resolutionStrategy.&force) }".into(), ANY),
        ("configurations.all { resolutionStrategy.capabilitiesResolution.all { } }".into(), ANY),
    ] {
        let text = format!("{APP_ROW}{rule}\n");
        let mut got = said(&[("build.gradle", &text)], "build.gradle");
        got.sort();
        assert_eq!(got, want, "{rule}");
    }
}

/// A block surely runs only where that is known of it.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_block_that_may_not_run_makes_a_rule_open() {
    let f = "it.resolutionStrategy.force('g:a:1.5')";
    for (body, want) in [
        (format!("0.times {{ q -> {f} }}"), MAYBE),
        (format!("x.never {{ q -> {f} }}"), MAYBE),
        (
            format!("try {{ throw new X()\n {f} }} catch (e) {{ }}"),
            MAYBE,
        ),
        (
            format!("try {{ assert x\n {f} }} catch (Throwable e) {{ }}"),
            MAYBE,
        ),
        (format!("try {{ println 1\n {f} }} catch (e) {{ }}"), MAYBE),
        (format!("throw new X()\n {f}"), MAYBE),
        (format!("assert true : {f}"), MAYBE),
        (format!("assert x\n {f}"), YES),
        (format!("if (x) throw new X()\n {f}"), YES),
        (format!("do {{ {f} }} while (x)"), MAYBE),
    ] {
        let text = format!("{APP_ROW}configurations.all {{ {body} }}\n");
        let got = said(&[("build.gradle", &text)], "build.gradle");
        // What is called beside it can say more.
        let got: Vec<String> = got.iter().map(|w| w.replace(" & force=?", "")).collect();
        assert_eq!(got, want, "{body}");
    }
    for (block, want) in [
        ("lazy", MAYBE),
        ("provider", MAYBE),
        ("repeat(0)", MAYBE),
        ("listOf<Int>().forEach", MAYBE),
        ("run", YES),
        ("afterEvaluate", YES),
    ] {
        let text = format!("{APP_ROW}{block} {{ {} }}\n", FORCE_5.trim_end());
        let got = said(&[("build.gradle.kts", &text)], "build.gradle.kts");
        assert_eq!(got, want, "{block}");
    }
}

/// What settings say in a block of the build is for its projects, whatever the
/// block is run on. By Gradle 7.6, 8.14 and 9.2, which has each of these.
#[test]
fn what_settings_say_of_projects_is_never_dropped() {
    let rule = FORCE_5.trim_end();
    for (ext, block, want) in [
        (".gradle", "gradle.lifecycle.beforeProject", MAYBE),
        (".gradle", "gradle.lifecycle.afterProject", MAYBE),
        (".gradle", "gradle.beforeProject", MAYBE),
        (".gradle", "gradle.allprojects", YES),
        (".gradle", "settings.gradle.allprojects", YES),
        (".gradle", "gradle.x", MAYBE),
        (".gradle", "x", MAYBE),
        (".gradle.kts", "gradle.lifecycle.beforeProject", MAYBE),
        (".gradle.kts", "gradle.beforeProject", MAYBE),
        (".gradle.kts", "gradle.allprojects", YES),
    ] {
        let (settings, build) = (format!("settings{ext}"), format!("build{ext}"));
        let text = format!("{block} {{ {rule} }}\n");
        let files = [(settings.as_str(), text.as_str()), (&build, APP_ROW)];
        assert_eq!(said(&files, &build), want, "{ext}: {block}");
    }
    // One that is applied to them says the same.
    let pins = format!("gradle.allprojects {{ {rule} }}\n");
    let files = [
        ("settings.gradle", "apply from: 'x.gradle'\n"),
        ("build.gradle", APP_ROW),
        ("x.gradle", pins.as_str()),
    ];
    assert_eq!(said(&files, "build.gradle"), YES);
}

/// The rows of a project without a script stand at the script that has them,
/// and go by the rules for that project. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_project_without_a_script_has_its_rules() {
    let rows = |rule: &str| format!("project(':app') {{\n {APP_ROW} {rule} }}\n");
    let run = |settings: &str, root: &str, more: &[(&str, &str)]| {
        let mut files = vec![("settings.gradle", settings), ("build.gradle", root)];
        files.extend_from_slice(more);
        said(&files, "build.gradle")
    };
    let include = "include 'app', 'lib'\n";
    assert_eq!(run(include, &rows(FORCE_5), &[]), YES);
    assert_eq!(run(include, &rows(""), &[]), NO);
    // By a block for all of them, by its name, and where no settings tell it.
    let all = format!("{}subprojects {{ {FORCE_5} }}\n", rows(""));
    assert_eq!(run(include, &all, &[]), YES);
    let other = format!("{}project(':lib') {{ {FORCE_5} }}\n", rows(""));
    assert_eq!(run(include, &other, &[]), NO);
    assert_eq!(run("", &rows(FORCE_5), &[]), YES);
    let renamed = "include 'x'\nproject(':x').name = 'app'\n";
    assert_eq!(run(renamed, &rows(FORCE_5), &[]), YES);
    let below = format!("subprojects {{\n {APP_ROW} {FORCE_5} }}\n");
    assert_eq!(run("", &below, &[]), YES);
    // Two of them that differ, and one beside the project of the script.
    let two = format!("{}project(':lib') {{\n {APP_ROW} }}\n", rows(FORCE_5));
    assert_eq!(run(include, &two, &[]), ["1.4 & force=1.5 ? ", "1.4 ? "]);
    let own = format!("{APP_ROW}{}", rows(FORCE_5));
    assert_eq!(run(include, &own, &[]), ["1.4 ? ", "1.4 & force=1.5 ? "]);
    // One with a script has its rows itself.
    let app = [("app/build.gradle", "")];
    assert_eq!(run(include, &rows(FORCE_5), &app), NO);
}

/// An enforced platform fixes each version that it has, and which those are is
/// not read. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn an_enforced_platform_makes_all_that_it_reaches_open() {
    let said_with = |app: &str, more: &[(&str, &str)]| {
        let app = format!("{app}\n{APP_ROW}");
        let mut files = vec![
            ("settings.gradle", "include 'app', 'lib', 'mid'\n"),
            ("build.gradle", ""),
            ("app/build.gradle", app.as_str()),
            (
                "gradle/libs.versions.toml",
                "[libraries]\nbom = \"g:bom:1\"\n",
            ),
        ];
        files.extend_from_slice(more);
        said(&files, "app/build.gradle")
    };
    let row = |dep: &str| format!("dependencies {{ {dep} }}");
    let bom = "enforcedPlatform('g:bom:1')";
    for (app, want) in [
        (row(&format!("implementation {bom}")), ANY),
        (row(&format!("implementation({bom})")), ANY),
        (row(&format!("add('implementation', {bom})")), ANY),
        (row("implementation enforcedPlatform(libs.bom)"), ANY),
        (row("implementation enforcedPlatform(project(':lib'))"), ANY),
        (
            format!(
                "def bom = dependencies.{bom}\n{}",
                row("implementation bom")
            ),
            ANY,
        ),
        (
            format!("def bom() {{ {bom} }}\n{}", row("implementation bom()")),
            ANY,
        ),
        // It reaches the classpath that has it, and no other.
        (
            row(&format!("testImplementation {bom}")),
            &["1.4 ? ", "1.4 ? force=?"],
        ),
        (row(&format!("annotationProcessor {bom}")), NO),
        (row("implementation platform('g:bom:1')"), NO),
        (row("implementation 'g:bom:1'"), NO),
    ] {
        let mut got = said_with(&app, &[]);
        got.sort();
        assert_eq!(got, want, "{app}");
    }
    // From one project to those that depend on it.
    let api = row(&format!("api {bom}"));
    let test = row(&format!("testImplementation {bom}"));
    let mid = row("implementation project(':lib')");
    for (app, lib, mid, want) in [
        ("implementation project(':lib')", api.as_str(), "", ANY),
        (
            "implementation platform(project(':lib'))",
            api.as_str(),
            "",
            ANY,
        ),
        (
            "implementation project(':mid')",
            api.as_str(),
            mid.as_str(),
            ANY,
        ),
        ("implementation project(':lib')", test.as_str(), "", NO),
        ("implementation project(':mid')", api.as_str(), "", NO),
    ] {
        let more = [("lib/build.gradle", lib), ("mid/build.gradle", mid)];
        assert_eq!(said_with(&row(app), &more), want, "{app} / {lib} / {mid}");
    }
}

/// The plugin `io.spring.dependency-management` gives each version by a rule
/// of its own. By Gradle 7.6, 8.14 and 9.2 with the plugin 1.1.7.
#[test]
fn the_dependency_management_of_spring_makes_versions_open() {
    let id = "io.spring.dependency-management";
    let boot = "id 'org.springframework.boot' version";
    for (start, want) in [
        (format!("plugins {{ id '{id}' version '1.1.7' }}"), ANY),
        (
            format!("plugins {{ id '{id}' version '1.1.7' apply false }}"),
            NO,
        ),
        (format!("apply plugin: '{id}'"), ANY),
        (format!("plugins.apply('{id}')"), ANY),
        (
            "apply plugin: io.spring.gradle.dependencymanagement.DependencyManagementPlugin".into(),
            ANY,
        ),
        ("plugins { alias(libs.plugins.spring) }".into(), ANY),
        (
            "dependencyManagement { imports { mavenBom 'g:bom:1' } }".into(),
            ANY,
        ),
        ("apply plugin: 'my.conv'".into(), ANY),
        // Version 1 applies it, and no later one does.
        ("apply plugin: 'spring-boot'".into(), ANY),
        (format!("plugins {{ {boot} '1.5.22.RELEASE' }}"), ANY),
        (format!("plugins {{ {boot} '3.3.1' }}"), NO),
    ] {
        let text = format!("{start}\n{APP_ROW}");
        let conv = format!("plugins {{ id '{id}' }}\n");
        let catalog = format!("[plugins]\nspring = {{ id = \"{id}\", version = \"1.1.7\" }}\n");
        let files = [
            ("settings.gradle", ""),
            ("build.gradle", text.as_str()),
            ("gradle/libs.versions.toml", catalog.as_str()),
            ("buildSrc/src/main/groovy/my.conv.gradle", conv.as_str()),
        ];
        assert_eq!(said(&files, "build.gradle"), want, "{start}");
    }
    let root = format!("subprojects {{ apply plugin: '{id}' }}");
    assert_eq!(
        said_by_root(".gradle", &root, &[]),
        (strings(ANY), strings(NO))
    );
}

/// A block behind the name of a project is for that project.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_condition_on_the_name_of_a_project_is_read() {
    let dep = "dependencies { api 'g:c:1' }";
    let rows = |ext: &str, block: &str| {
        let (settings, build) = (format!("settings{ext}"), format!("build{ext}"));
        let files = [
            (settings.as_str(), "include(\"app\", \"lib\")\n"),
            (build.as_str(), block),
            ("app/build.gradle", ""),
            ("lib/build.gradle", ""),
        ];
        modules_with(&files, "g:c")
    };
    let (app, lib) = (["app/build.gradle"], ["lib/build.gradle"]);
    let both = ["app/build.gradle", "lib/build.gradle"];
    for (cond, want) in [
        ("name == 'app'", &app[..]),
        ("it.name == 'app'", &app),
        ("project.name == 'app'", &app),
        ("path == ':app'", &app),
        ("name != 'app'", &lib),
        ("name in ['app', 'x']", &app),
        ("name == 'app' && x", &app),
        ("name == 'app' || x", &both),
        ("x", &both),
        ("x.name == 'app'", &both),
    ] {
        let block = format!("subprojects {{ if ({cond}) {{ {dep} }} }}");
        assert_eq!(rows(".gradle", &block), want, "{cond}");
    }
    let other = format!("subprojects {{ if (name == 'app') {{ }} else {{ {dep} }} }}");
    assert_eq!(rows(".gradle", &other), lib);
    let named = format!("subprojects {{ p -> if (p.name == 'app') {{ p.{dep} }} }}");
    assert_eq!(rows(".gradle", &named), app);
    let own = format!("def n = 'lib'\nsubprojects {{ if (name == n) {{ {dep} }} }}");
    assert_eq!(rows(".gradle", &own), lib);
    let kotlin = "subprojects { if (name == \"app\") { dependencies { \"api\"(\"g:c:1\") } } }";
    assert_eq!(rows(".gradle.kts", kotlin), app);
}

/// In builds that are run together a project takes the place of the package of
/// its name. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_project_of_an_included_build_replaces_a_package() {
    let inc = format!("group = 'g'\n{APP_ROW}");
    let run = |settings: &str, name: &str, of: &str| {
        let name = format!("rootProject.name = '{name}'\n");
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", APP_ROW),
            ("inc/settings.gradle", name.as_str()),
            ("inc/build.gradle", inc.as_str()),
        ];
        said(&files, of)
    };
    let with = "includeBuild 'inc'\n";
    assert_eq!(run(with, "a", "build.gradle"), ANY);
    // Also in the build itself.
    assert_eq!(run(with, "a", "inc/build.gradle"), ANY);
    assert_eq!(run(with, "b", "build.gradle"), NO);
    // One that is there and is not run with it.
    assert_eq!(run("", "a", "build.gradle"), NO);
    assert_eq!(run("includeBuild(x)\n", "a", "build.gradle"), ANY);
    // `buildSrc` is run with what the build includes, and the build with what
    // `buildSrc` includes. The projects of `buildSrc` take no place.
    let run = |main: &str, src: &str, name: &str, of: &str| {
        let name = format!("rootProject.name = '{name}'\n");
        let files = [
            ("settings.gradle", main),
            ("build.gradle", APP_ROW),
            ("buildSrc/settings.gradle", src),
            ("buildSrc/build.gradle", APP_ROW),
            ("buildSrc/a/build.gradle", ""),
            ("inc/settings.gradle", name.as_str()),
            ("inc/build.gradle", ""),
        ];
        said(&files, of)
    };
    let (with, from_src) = ("includeBuild 'inc'\n", "includeBuild '../inc'\n");
    let own = "include 'a'\n";
    for of in ["build.gradle", "buildSrc/build.gradle"] {
        assert_eq!(run(with, "", "a", of), ANY, "{of}");
        assert_eq!(run("", from_src, "a", of), ANY, "{of}");
        assert_eq!(run("", own, "b", of), NO, "{of}");
        assert_eq!(run(with, own, "b", of), NO, "{of}");
    }
}

/// A name of the project that the script gives another meaning is read as that.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_name_that_the_script_declares_is_its_own() {
    let rule = FORCE_5.trim_end();
    for (text, app, root) in [
        (
            format!("def subprojects = [project]\nsubprojects.each {{ {rule} }}"),
            NO,
            MAYBE,
        ),
        (
            format!("def configurations = project(':app').configurations\n{rule}"),
            MAYBE,
            MAYBE,
        ),
        // One in another block, or behind it, is not meant.
        (format!("{rule}\ndef configurations = 1"), NO, YES),
        (format!("x {{ def configurations = 1 }}\n{rule}"), NO, YES),
        (
            format!("def f(Project configurations) {{ }}\n{rule}"),
            NO,
            YES,
        ),
    ] {
        let got = said_by_root(".gradle", &text, &[]);
        assert_eq!(got, (strings(app), strings(root)), "{text}");
    }
    // In `configurations {` a block can be that of the project too.
    let java = "configurations { java { all { resolutionStrategy.force('g:a:1.5') } } }";
    assert_eq!(
        said_by_root(".gradle", java, &[]),
        (strings(MAYBE), strings(MAYBE))
    );
    // Which `compileClasspath` that is goes by the version of Gradle.
    for (name, want) in [
        ("classpath", NO),
        ("compileClasspath", &["1.4 ? ", "1.4 ? force=1.5"]),
    ] {
        let block = format!(
            "buildscript {{ configurations {{ {name} {{ resolutionStrategy.force('g:a:1.5') }} }} }}"
        );
        let (_, mut root) = said_by_root(".gradle", &block, &[]);
        root.sort();
        assert_eq!(root, want, "{name}");
    }
    // A rule of a strategy in a block for a project is of the strategy.
    let inner =
        "configurations.all { project(':app').with { resolutionStrategy.force('g:a:1.5') } }";
    assert_eq!(
        said_by_root(".gradle", inner, &[]),
        (strings(NO), strings(YES))
    );
    // Neither has a configuration such a rule: it is of the strategy around it.
    let inner = "subprojects { configurations.all { resolutionStrategy { rootProject.configurations.whenObjectAdded { force('g:a:1.5') } } } }";
    assert_eq!(
        said_by_root(".gradle", inner, &[]),
        (strings(MAYBE), strings(NO))
    );
    // `null.with { ... }` is run with the names around it.
    let none = format!("subprojects.find {{ it.name == 'x' }}.with {{ {rule} }}");
    assert_eq!(
        said_by_root(".gradle", &none, &[]),
        (strings(MAYBE), strings(MAYBE))
    );
}

/// Each form of a condition and of a name in a rule. By Gradle 7.6, 8.14 and
/// 9.2.
#[test]
fn the_forms_of_a_rule_are_read_as_gradle_reads_them() {
    let three = &["1.4 & force=1.3 ? "][..];
    let maybe = &["1.4 ? force=1.3"][..];
    for (body, want) in [
        // It goes by the group, and is not read.
        (
            "if (requested.group.toLowerCase() == 'g') useVersion('1.3')",
            maybe,
        ),
        ("if (requested.name.endsWith('')) useVersion('1.3')", three),
        ("if (requested.name.contains('')) useVersion('1.3')", three),
        ("if (requested.name.endsWith('b')) useVersion('1.3')", NO),
        // A name that is declared in a block is not known behind it.
        (
            "if (x) { def n = requested.name }\n if (n == 'b') useVersion('1.3')",
            ANY,
        ),
        (
            "if (requested.group == 'h') { println 1 } else { return }\n useVersion('1.3')",
            NO,
        ),
        (
            "if (requested.group == 'h') { return } else { println 1 }\n useVersion('1.3')",
            three,
        ),
        (
            "def v = pin x\n if (requested.group == 'h') useVersion('1.3')",
            ANY,
        ),
        // That is no text here.
        ("if (requested.module == 'a') useVersion('1.3')", maybe),
        ("if (requested.group == 'h' ? x : y) useVersion('1.3')", ANY),
        ("if (!(requested.name in ['b'])) useVersion('1.3')", three),
        ("if ('g' == requested.group) useVersion('1.3')", three),
        ("if (requested.module.group == 'h') useVersion('1.3')", NO),
        (
            "if (requested.moduleIdentifier.group == 'h') useVersion('1.3')",
            ANY,
        ),
        (
            "if (\"${requested.group}:${requested.name}\" == 'g:a') useVersion('1.3')",
            three,
        ),
        (
            "def g = requested.group\n if (g == 'h') useVersion('1.3')",
            NO,
        ),
    ] {
        assert_eq!(said_by_each(".gradle", body), want, "{body}");
    }
    for (body, want) in [
        (
            "if (requested.name !in listOf(\"b\")) useVersion(\"1.3\")",
            three,
        ),
        (
            "if (requested.name !in listOf(\"a\")) useVersion(\"1.3\")",
            NO,
        ),
        (
            "when (requested.group) { \"g\" -> println(\"x\")\n else -> useVersion(\"1.3\") }",
            NO,
        ),
    ] {
        assert_eq!(said_by_each(".gradle.kts", body), want, "{body}");
    }
    // What the script declares is meant and not what the rule is called with.
    for (declares, body) in [
        (
            "def requested = [group: 'h']",
            "if (requested.group == 'h') useVersion('1.3')",
        ),
        (
            "def useVersion(v) { }",
            "if (requested.group == 'h') useVersion('1.3')",
        ),
    ] {
        let text = format!(
            "{declares}\n{APP_ROW}configurations.all {{ resolutionStrategy.eachDependency {{ {body} }} }}\n"
        );
        assert_eq!(
            said(&[("build.gradle", &text)], "build.gradle"),
            ANY,
            "{declares}"
        );
    }
    let catalog = "[libraries]\nb = \"g:b:1.5\"\na = \"g:a:1.5\"\n";
    for (body, want) in [
        (
            "substitute module('g:b') using module(libs.b.get().toString())",
            NO,
        ),
        (
            "substitute module('g:b') using module(libs.a.get().toString())",
            ANY,
        ),
        (
            "substitute module('g:b') using module(libs.x.get().toString())",
            ANY,
        ),
        (
            "all { d -> if (d.requested.name == 'b') d.useTarget('h:b:1') }",
            ANY,
        ),
        (
            "all { d -> if (d.requested.module == 'b') d.useTarget('h:b:1') }",
            NO,
        ),
        (
            "all { d -> if (d.requested.module.group == 'h') d.useTarget('h:b:1') }",
            ANY,
        ),
        (
            "all { d -> if (d.requested.moduleIdentifier.group == 'h') d.useTarget('h:b:1') }",
            NO,
        ),
    ] {
        let text = format!(
            "{APP_ROW}configurations.all {{ resolutionStrategy.dependencySubstitution {{ {body} }} }}\n"
        );
        let files = [
            ("build.gradle", text.as_str()),
            ("gradle/libs.versions.toml", catalog),
        ];
        assert_eq!(said(&files, "build.gradle"), want, "{body}");
    }
    // One that runs behind the rest of the script is not replaced by it.
    let each = |v: &str| {
        format!(
            "configurations.all {{ resolutionStrategy.eachDependency {{ useVersion('{v}') }} }}"
        )
    };
    let text = format!(
        "{APP_ROW}afterEvaluate {{ {} }}\n{}\n",
        each("1.6"),
        each("1.5")
    );
    assert_eq!(
        said(&[("build.gradle", &text)], "build.gradle"),
        ["1.4 & force=1.5 & force=1.6 ? "]
    );
}

/// Which project a rule or a row is of. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_project_is_told_from_the_others() {
    let rule = FORCE_5.trim_end();
    // Of `gradle.lifecycle`, and not of `gradle`, it is run on the project.
    let of = |hook: &str| said_by_root(".gradle", &format!("{hook} {{ {rule} }}"), &[]);
    assert_eq!(
        of("gradle.lifecycle.beforeProject"),
        (strings(MAYBE), strings(MAYBE))
    );
    assert_eq!(of("gradle.beforeProject"), (strings(NO), strings(MAYBE)));
    // Settings can give a project another name, which is the one of its path.
    let named = format!("project(':app') {{ {rule} }}\n");
    let files = [
        (
            "settings.gradle",
            "include 'x'\nproject(':x').name = 'app'\n",
        ),
        ("build.gradle", named.as_str()),
        ("x/build.gradle", APP_ROW),
    ];
    assert_eq!(said(&files, "x/build.gradle"), YES);
    // Its own name is no package where no other build is run with it.
    let files = [
        ("settings.gradle", "include 'a'\n"),
        ("build.gradle", APP_ROW),
        ("a/build.gradle", ""),
    ];
    assert_eq!(said(&files, "build.gradle"), NO);
    // `buildSrc` is a build of its own and does not make it one either.
    let files = [
        ("settings.gradle", "include 'a'\n"),
        ("build.gradle", APP_ROW),
        ("a/build.gradle", ""),
        ("buildSrc/build.gradle", ""),
    ];
    assert_eq!(said(&files, "build.gradle"), NO);
    // Which projects there are is not known.
    let some = format!("subprojects {{ if (name == 'x') {{\n {APP_ROW} {rule} }} }}\n");
    assert_eq!(said(&[("build.gradle", &some)], "build.gradle"), MAYBE);
    // A condition on two projects says nothing of one.
    let two = "subprojects { p -> p.childProjects.values().each { q ->\n if (p.name == 'app' && q.name == 'z') { p.dependencies { api 'g:c:1' } } } }";
    let files = [
        ("settings.gradle", "include 'app:z', 'lib:z'\n"),
        ("build.gradle", two),
        ("app/build.gradle", ""),
        ("lib/build.gradle", ""),
    ];
    assert_eq!(modules_with(&files, "g:c"), ["app/build.gradle"]);
    // In Kotlin brackets on a line of their own are no arguments.
    let text = format!(
        "{APP_ROW}configurations {{\n val mine by configurations.getting\n (artifacts) {{ archives(x) }}\n}}\n"
    );
    assert_eq!(said(&[("build.gradle.kts", &text)], "build.gradle.kts"), NO);
}

/// What is said of `g:a` for the script in `folder`, with a rule in the root
/// script for some projects.
fn said_in(folder: &str, ext: &str, settings: &str, root: &str) -> Vec<String> {
    let names = ["settings", "build"].map(|name| format!("{name}{ext}"));
    let script = format!("{folder}/build{ext}");
    let files = [
        (names[0].as_str(), settings),
        (names[1].as_str(), root),
        (script.as_str(), APP_ROW),
        ("lib/build.gradle", APP_ROW),
    ];
    said(&files, &script)
}

/// A project has the name that the settings give it, and not that of its
/// folder. What goes by a name that is not known may hold. By Gradle 7.6, 8.14
/// and 9.2.
#[test]
fn a_project_has_the_name_that_its_settings_give_it() {
    let rule = FORCE_5.trim_end();
    let moved = "include 'core', 'lib'\nproject(':core').projectDir = file('modules/my-core')\n";
    let renamed = "include 'my', 'lib'\nproject(':my').name = 'core'\n";
    let looped = "include 'core', 'lib'\nrootProject.children.each { it.name = x + it.name }\n";
    let read = "include 'core', 'lib'\nrootProject.children.each { it.name = 'r-' + it.name }\n";
    for (settings, folder, cond, want) in [
        (read, "core", "name == 'core'", NO),
        (read, "core", "name == 'r-core'", MAYBE),
        (read, "core", "path == ':r-core'", MAYBE),
        (read, "core", "name.startsWith('core')", NO),
        (moved, "modules/my-core", "name == 'core'", MAYBE),
        (moved, "modules/my-core", "name == 'my-core'", NO),
        (moved, "modules/my-core", "project.name == 'core'", MAYBE),
        (moved, "modules/my-core", "it.name == 'core'", MAYBE),
        (moved, "modules/my-core", "path == ':core'", MAYBE),
        (moved, "modules/my-core", "path == ':modules:my-core'", NO),
        (moved, "modules/my-core", "name in ['core', 'x']", MAYBE),
        (moved, "modules/my-core", "name in ['my-core', 'x']", NO),
        (moved, "modules/my-core", "name.startsWith('co')", MAYBE),
        (moved, "modules/my-core", "name.startsWith('my')", NO),
        (moved, "modules/my-core", "name.endsWith('ore')", MAYBE),
        (moved, "modules/my-core", "name.endsWith('y-core')", NO),
        (moved, "modules/my-core", "name != 'core'", NO),
        (renamed, "my", "name == 'core'", MAYBE),
        (renamed, "my", "name == 'my'", NO),
        (renamed, "my", "path == ':my'", NO),
        (looped, "core", "name == 'core'", MAYBE),
        (looped, "core", "name == 'r-core'", MAYBE),
        (looped, "core", "name == 'z'", MAYBE),
        (looped, "core", "path == ':r-core'", MAYBE),
        (looped, "core", "name.startsWith('r')", MAYBE),
        (looped, "core", "name.endsWith('x')", MAYBE),
        (looped, "core", "name in ['x']", MAYBE),
    ] {
        let root = format!("subprojects {{ if ({cond}) {{ {rule} }} }}\n");
        let got = said_in(folder, ".gradle", settings, &root);
        assert_eq!(got, want, "{settings} {cond}");
    }
    for (settings, folder, block, want) in [
        (
            moved,
            "modules/my-core",
            "configure(subprojects.findAll { it.name == 'core' })",
            YES,
        ),
        (
            moved,
            "modules/my-core",
            "configure(subprojects.findAll { it.name == 'my-core' })",
            NO,
        ),
        (
            moved,
            "modules/my-core",
            "configure(subprojects.findAll { it.path != ':core' })",
            NO,
        ),
        (moved, "modules/my-core", "project(':core')", YES),
        (renamed, "my", "project(':core')", YES),
        (
            looped,
            "core",
            "configure(subprojects.findAll { it.name == 'r-core' })",
            MAYBE,
        ),
        (
            looped,
            "core",
            "configure(subprojects.findAll { it.name != 'x' })",
            MAYBE,
        ),
        (looped, "core", "project(':r-core')", MAYBE),
        (read, "core", "project(':r-core')", YES),
        (read, "core", "project(':r-lib')", NO),
        (looped, "core", "subprojects", YES),
        // Whatever its name is, it is not the root project.
        (looped, "core", "project(':')", NO),
    ] {
        let root = format!("{block} {{ {rule} }}\n");
        let got = said_in(folder, ".gradle", settings, &root);
        assert_eq!(got, want, "{settings} {block}");
    }
    let rule = FORCE_5.trim_end();
    let kotlin = "include(\"core\")\nproject(\":core\").projectDir = file(\"modules/my-core\")\n";
    let applied = "include(\"core\")\nproject(\":core\").apply { name = \"x\" }\n";
    for (settings, folder, block, want) in [
        (kotlin, "modules/my-core", "if (name == \"core\")", MAYBE),
        (
            kotlin,
            "modules/my-core",
            "if (name in listOf(\"my-core\"))",
            NO,
        ),
        (kotlin, "modules/my-core", "if (path == \":core\")", MAYBE),
        (applied, "core", "if (name == \"x\")", MAYBE),
        (applied, "core", "if (name == \"core\")", NO),
    ] {
        let root = format!("subprojects {{ {block} {{ {rule} }} }}\n");
        let got = said_in(folder, ".gradle.kts", settings, &root);
        assert_eq!(got, want, "{settings} {block}");
    }
    let when = format!("subprojects {{ when (name) {{ \"core\" -> {{ {rule} }} }} }}\n");
    assert_eq!(
        said_in("modules/my-core", ".gradle.kts", kotlin, &when),
        MAYBE
    );
}

/// The root project has the name that the settings give it, else that of a
/// folder that is not known. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn the_root_project_can_have_a_name_that_is_not_known() {
    let root = |settings: &str, cond: &str| {
        let rule = FORCE_5.trim_end();
        let text = format!("{APP_ROW}allprojects {{ if ({cond}) {{ {rule} }} }}\n");
        let files = [("settings.gradle", settings), ("build.gradle", &text)];
        said(&files, "build.gradle")
    };
    for (settings, cond, want) in [
        ("rootProject.name = 'root'", "name == 'root'", MAYBE),
        ("rootProject.name = 'root'", "name == 'x'", NO),
        (
            "rootProject.name = 'x'\nrootProject.name = 'root'",
            "name == 'x'",
            NO,
        ),
        ("settings.rootProject.name = 'root'", "name == 'x'", NO),
        ("rootProject.setName('root')", "name == 'x'", NO),
        ("rootProject.with { name = 'root' }", "name == 'x'", NO),
        ("rootProject.name = 'ro' + 'ot'", "name == 'x'", NO),
        ("rootProject.name = 'ro' + y", "name == 'x'", MAYBE),
        ("rootProject.name = \"$x\"", "name == 'x'", MAYBE),
        ("if (x) rootProject.name = 'root'", "name == 'x'", MAYBE),
        ("def p = rootProject\np.name = 'root'", "name == 'x'", NO),
        ("def p = y\np.name = 'root'", "name == 'x'", MAYBE),
        ("", "name == 'x'", MAYBE),
        ("", "path == ':x'", NO),
        ("", "path == ':'", MAYBE),
        // That is no name of a project.
        (
            "rootProject.name = 'root'\npluginManagement { repositories { maven { name = 'x' } } }",
            "name == 'x'",
            NO,
        ),
        (
            "rootProject.name = 'root'\ndef name = 'x'",
            "name == 'x'",
            NO,
        ),
    ] {
        assert_eq!(root(settings, cond), want, "{settings} {cond}");
    }
    // The folder of a build in the repository is known.
    let text = format!(
        "{APP_ROW}allprojects {{ if (name == 'x') {{ {} }} }}\n",
        FORCE_5.trim_end()
    );
    let of = |folder: &str| {
        let files = [("settings.gradle", ""), ("build.gradle", &text[..])]
            .map(|(name, text)| (format!("{folder}/{name}"), text));
        let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (p.as_str(), *t)).collect();
        said(&files, &format!("{folder}/build.gradle"))
    };
    assert_eq!((of("x"), of("y")), (strings(MAYBE), strings(NO)));
}

/// What a block for a project by its name declares stays with that project.
/// By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_dependency_goes_to_the_project_of_the_name() {
    let settings = "include 'core', 'lib'\nproject(':core').projectDir = file('modules/my-core')\n";
    let rows = |settings: &str, block: &str| {
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", block),
            ("modules/my-core/build.gradle", ""),
            ("lib/build.gradle", ""),
        ];
        modules_with(&files, "g:c")
    };
    let dep = "dependencies { api 'g:c:1' }";
    let core = ["modules/my-core/build.gradle"];
    for block in [
        "subprojects { if (name == 'core') {",
        "configure(subprojects.findAll { it.name == 'core' }) { if (x) {",
        "project(':core') { if (x) {",
    ] {
        assert_eq!(
            rows(settings, &format!("{block} {dep} }} }}")),
            core,
            "{block}"
        );
    }
    // Which of them it is, is not known.
    let open =
        "include 'core', 'lib'\nrootProject.children.each { it.projectDir = file(x + it.name) }\n";
    let block = format!("subprojects {{ if (name == 'core') {{ {dep} }} }}");
    let all = [
        "build.gradle",
        "lib/build.gradle",
        "modules/my-core/build.gradle",
    ];
    assert_eq!(rows(open, &block), all);
    // A folder that looks like that of the project need not be it.
    let files = [
        (
            "settings.gradle",
            "include 'core', 'lib'\nproject(x).projectDir = y\n",
        ),
        (
            "build.gradle",
            "project(':core') { dependencies { api 'g:c:1' } }\n",
        ),
        ("core/build.gradle", ""),
        ("lib/build.gradle", ""),
    ];
    let both = ["core/build.gradle", "lib/build.gradle"];
    assert_eq!(modules_with(&files, "g:c"), both);
    // By its path too, and where it stands its version is not known.
    let block = format!("project(':core') {{ {dep} }}");
    assert_eq!(rows(open, &block), all);
    let files = [
        ("settings.gradle", open),
        (
            "build.gradle",
            "project(':core') { dependencies { api 'g:a:1.4' } }",
        ),
        ("modules/my-core/build.gradle", ""),
    ];
    assert_eq!(said(&files, "build.gradle"), [" ? force=?"]);
}

/// The publication of a project has the name that its settings give it.
#[test]
fn a_publication_has_the_name_of_the_settings() {
    let settings = "include 'core', 'a', 'b'\nproject(':core').projectDir = file('modules/my-core')\nproject(':a').name = 'x'\nproject(':x').name = 'y'\n";
    let files = [
        ("settings.gradle", settings),
        ("build.gradle", "allprojects { group = 'g' }\n"),
        ("modules/my-core/build.gradle", ""),
        ("a/build.gradle", ""),
        (
            "b/build.gradle",
            "dependencies { api project(':y')\n api project(':core') }",
        ),
    ];
    let out = run(&files);
    let names: Vec<String> = pubs(&out).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["g:b", "g:core", "g:y"]);
    let named = |name: &str| deps(&out, "b/build.gradle", name).len();
    assert_eq!((named("g:y"), named("g:core")), (1, 1));
}

/// In Groovy a text with a value in it is no `String`: `==` compares what they
/// say, and `equals`, `in` and `contains` do not find it. By Gradle 7.6, 8.14
/// and 9.2.
#[test]
fn a_text_with_a_value_in_it_is_compared_as_the_language_does() {
    let three = &["1.4 & force=1.3 ? "][..];
    const BOTH: &str = "\"${requested.group}:${requested.name}\"";
    let groovy: &[(&str, &[&str])] = &[
        ("BOTH == 'g:a'", three),
        ("'g:a' == BOTH", three),
        ("BOTH != 'g:a'", NO),
        ("BOTH in ['g:a']", NO),
        ("!(BOTH in ['g:a'])", three),
        ("BOTH.equals('g:a')", NO),
        ("'g:a'.equals(BOTH)", NO),
        ("['g:a', 'g:b'].contains(BOTH)", NO),
        ("['g:a': 1].containsKey(BOTH)", ANY),
        ("['g:a': 1][BOTH]", ANY),
        ("BOTH.toString() == 'g:a'", ANY),
        ("BOTH.toString() in ['g:a']", ANY),
        ("\"${requested.name}\" in ['a']", NO),
        ("\"${requested.name}\" == 'a'", three),
        ("\"${requested.group}\" == 'h'", NO),
        ("\"$requested.group:$requested.name\" == 'g:a'", three),
        ("\"$requested.name\" == 'a'", three),
        ("\"$requested.name-x\" == 'a'", NO),
        ("\"${requested.name}.x\" == 'a.x'", ANY),
        ("\"${requested.name}:${requested.group}\" == 'a:g'", ANY),
        ("\"${requested.group}g${requested.name}\" == 'g:a'", ANY),
        ("\"${requested.group}a${requested.name}g\" == 'ga'", NO),
        ("requested.name in ['a']", three),
        ("requested.name.equals('a')", three),
        ("requested.name in [\"${x}\"]", ANY),
    ];
    for (cond, want) in groovy {
        let body = format!("if ({}) useVersion('1.3')", cond.replace("BOTH", BOTH));
        assert_eq!(said_by_each(".gradle", &body), *want, "{cond}");
    }
    let switch = format!("switch ({BOTH}) {{ case 'g:a': useVersion('1.3'); break }}");
    assert_eq!(said_by_each(".gradle", &switch), ANY);
    let kotlin: &[(&str, &[&str])] = &[
        ("BOTH == \"g:a\"", three),
        ("BOTH in listOf(\"g:a\")", three),
        ("BOTH.equals(\"g:a\")", three),
        ("setOf(\"g:a\").contains(BOTH)", three),
        // The value ends before the dot.
        ("\"$requested.group:$requested.name\" == \"g:a\"", NO),
        ("\"$requested.group:$requested.name\" != \"g:a\"", three),
        ("\"$requested.name\" == \"a\"", NO),
        ("\"$requested.name\" == \"g:a:1.4.name\"", ANY),
        ("\"${requested.name}\" == \"a\"", three),
        ("\"$requested\" == \"g:a:1.4\"", ANY),
    ];
    for (cond, want) in kotlin {
        let body = format!("if ({}) useVersion(\"1.3\")", cond.replace("BOTH", BOTH));
        assert_eq!(said_by_each(".gradle.kts", &body), *want, "{cond}");
    }
    let named = "val g = requested.group\n val n = requested.name\n if (\"$g:$n\" == \"g:a\") useVersion(\"1.3\")";
    assert_eq!(said_by_each(".gradle.kts", named), three);
}

/// A function of the script comes before the one that everybody knows. By
/// Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_function_of_the_script_is_not_the_one_of_its_name() {
    let list = "fun listOf(x: String) = kotlin.collections.listOf(\"z\" + x)\n";
    let starts = "fun String.startsWith(x: String) = false\n";
    let imported = "import my.own.listOf\n";
    let known = "import kotlin.collections.listOf\nimport org.gradle.api.artifacts.*\n";
    let three = &["1.4 & force=1.3 ? "][..];
    for (declares, cond, want) in [
        (list, "requested.name in listOf(\"a\")", ANY),
        (imported, "requested.name in listOf(\"a\")", ANY),
        (known, "requested.name in listOf(\"a\")", three),
        (list, "requested.name == \"a\"", three),
        (starts, "requested.name.startsWith(\"a\")", ANY),
        (list, "requested.name.startsWith(\"a\")", three),
    ] {
        let text = format!(
            "{declares}{APP_ROW}configurations.all {{ resolutionStrategy.eachDependency {{ if ({cond}) useVersion(\"1.3\") }} }}\n"
        );
        let got = said(&[("build.gradle.kts", &text)], "build.gradle.kts");
        assert_eq!(got, want, "{declares} {cond}");
    }
    let force = |declares: &str| {
        let text = format!(
            "{declares}{APP_ROW}configurations.all {{ resolutionStrategy {{ force(listOf(\"g:a:1.5\")) }} }}\n"
        );
        said(&[("build.gradle.kts", &text)], "build.gradle.kts")
    };
    assert_eq!((force(""), force(list)), (strings(YES), strings(ANY)));
    assert_eq!(force(imported), ANY);
    // What an imported one does with a configuration is not known.
    let call = |declares: &str| {
        let text = format!("{declares}{APP_ROW}configurations.all {{ pin() }}\n");
        said(&[("build.gradle.kts", &text)], "build.gradle.kts")
    };
    assert_eq!(
        (call("import my.own.pin\n"), call("")),
        (strings(ANY), strings(ANY))
    );
    let rule = FORCE_5.trim_end();
    for (block, want) in [
        (
            "configure(subprojects.filter { it.name in listOf(\"lib\") })",
            MAYBE,
        ),
        ("configure(listOf(project(\":lib\")))", MAYBE),
        ("subprojects { if (name in listOf(\"lib\"))", MAYBE),
    ] {
        let close = if block.contains(" if ") { " }" } else { "" };
        let root = format!("{list}{block} {{ {rule} }}{close}\n");
        let got = said_by_root(".gradle.kts", &root, &[]).0;
        assert_eq!(got, want, "{block}");
    }
}

/// What a project without a script takes counts where it is said, also where a
/// project with one takes it too. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_project_without_a_script_is_never_left_out() {
    let build = |root: &str, lib: &str| {
        let files = [
            ("settings.gradle", "include 'x', 'lib'\n"),
            ("build.gradle", root),
            ("lib/build.gradle", lib),
        ];
        (
            said(&files, "build.gradle"),
            said(&files, "lib/build.gradle"),
        )
    };
    let rule = FORCE_5.trim_end();
    let row = APP_ROW.trim_end();
    let both = &["1.4 ? ", "1.4 & force=1.5 ? "][..];
    // The root project takes 1.4, and `:x` 1.5.
    let all = format!("allprojects {{ {row} }}\nsubprojects {{ {rule} }}\n");
    assert_eq!(build(&all, ""), (strings(both), strings(YES)));
    let one = format!("allprojects {{ {row} }}\nproject(':x') {{ {rule} }}\n");
    assert_eq!(build(&one, ""), (strings(both), strings(NO)));
    // The root project has it not.
    let sub = format!("subprojects {{ {row} }}\nproject(':x') {{ {rule} }}\n");
    assert_eq!(build(&sub, ""), (strings(YES), strings(NO)));
    let files = [
        ("settings.gradle", "include 'x', 'lib'\n"),
        ("build.gradle", sub.as_str()),
        ("lib/build.gradle", ""),
    ];
    assert_eq!(
        modules_with(&files, "g:a"),
        ["build.gradle", "lib/build.gradle"]
    );
    // Each of them has a script.
    let alone = format!("subprojects {{ {row} }}\n");
    let files = [
        ("settings.gradle", "include 'lib'\n"),
        ("build.gradle", alone.as_str()),
        ("lib/build.gradle", ""),
    ];
    assert_eq!(modules_with(&files, "g:a"), ["lib/build.gradle"]);
}

/// An enforced platform goes on to what depends on a project that has it, with
/// a script or without. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn an_enforced_platform_is_passed_on_by_a_project_without_a_script() {
    let lib = |settings: &str, more: &str, on: &str| {
        let root = format!(
            "project(':x') {{ dependencies {{ api enforcedPlatform('g:bom:1') }} }}\n{more}"
        );
        let lib = format!("{APP_ROW}dependencies {{ implementation {on} }}\n");
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", root.as_str()),
            ("lib/build.gradle", lib.as_str()),
        ];
        said(&files, "lib/build.gradle")
    };
    let plain = "include 'x', 'y', 'lib'\n";
    let on =
        |path: &str| format!("project(':{path}') {{ dependencies {{ api project(':x') }} }}\n");
    assert_eq!(lib(plain, "", "project(':x')"), ANY);
    assert_eq!(lib(plain, "", "projects.x"), ANY);
    assert_eq!(lib(plain, "", "project(':y')"), NO);
    assert_eq!(lib(plain, "", "projects.y"), NO);
    // From one to the next where one of them is not known.
    let of_any = "project(':y') { dependencies { api project(z) } }\n";
    assert_eq!(lib(plain, of_any, "project(':y')"), ANY);
    assert_eq!(lib(plain, &on("y"), "project(':y')"), ANY);
    // Which project it is, is not known.
    assert_eq!(lib(plain, "", "project(z)"), ANY);
    assert_eq!(lib(plain, "", "project(':z')"), ANY);
    let renamed = "include 'w', 'lib'\nproject(':w').name = 'x'\n";
    assert_eq!(lib(renamed, "", "project(':x')"), ANY);
}

/// Which version of a range is forced goes by all that there are. By Gradle
/// 7.6, 8.14 and 9.2.
#[test]
fn a_forced_range_says_only_what_is_outside_of_it() {
    use crate::version::Compat::{Outside, Satisfies, Unknown};
    let verdict = |v: &str, published: &str| {
        let body = format!("if (requested.name == 'a') useVersion('{v}')");
        let text = format!(
            "{APP_ROW}configurations.all {{ resolutionStrategy.eachDependency {{ {body} }} }}\n"
        );
        let out = run(&[("build.gradle", &text)]);
        let ways = &out.together.iter().find(|t| t.1 == "g:a").expect("said").2;
        crate::version::compat_together(ways, Some(published)).0
    };
    for (v, published, want) in [
        ("[1.3,1.6]", "1.5", Unknown),
        ("[1.3,1.6]", "1.6", Unknown),
        ("[1.3,1.6]", "1.7", Outside),
        ("[1.3,1.6]", "1.2", Outside),
        ("[1.3,1.6)", "1.6", Outside),
        ("[1.3,)", "1.9", Unknown),
        ("[1.5]", "1.5", Satisfies),
        ("[1.5]", "1.6", Outside),
        ("1.+", "1.5", Unknown),
        ("1.5", "1.5", Satisfies),
    ] {
        assert_eq!(verdict(v, published), want, "{v} {published}");
    }
}

/// A build that is included in a branch or by a computed path takes the place
/// of packages too. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_build_that_may_be_included_counts() {
    let run = |settings: &str, inc: &str| {
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", APP_ROW),
            ("inc/settings.gradle", inc),
            ("inc/build.gradle", "group = 'g'\n"),
        ];
        said(&files, "build.gradle")
    };
    let a = "rootProject.name = 'a'\n";
    for settings in [
        "if (x) includeBuild it",
        "if (x) includeBuild 'inc'",
        "if (x) y() else includeBuild it",
        "['inc'].each { if (x) includeBuild it }",
        "x && includeBuild('inc')",
        "x.each(this.&includeBuild)",
    ] {
        assert_eq!(run(settings, a), ANY, "{settings}");
    }
    assert_eq!(run("", a), NO);
    // One that is included by its path in a branch is no other.
    let of_none = "if (x) include 'app'\n";
    let out = super::tests::run(&[("settings.gradle", of_none), ("app/build.gradle", "")]);
    let app = &out.modules[module(&out, "app/build.gradle").0 as usize];
    assert_eq!(app.provenance.path, "settings.gradle");
    let files = [
        ("settings.gradle", "if (x) includeBuild 'inc'\n"),
        ("build.gradle", APP_ROW),
        ("inc/settings.gradle", "rootProject.name = 'b'\n"),
        ("inc/build.gradle", ""),
        ("other/settings.gradle", a),
        ("other/build.gradle", ""),
    ];
    assert_eq!(said(&files, "build.gradle"), NO);
    // One whose name is not known can be any of the group.
    let of = |name: &str| {
        run(
            "includeBuild 'inc'",
            &format!("rootProject.name = {name}\n"),
        )
    };
    assert_eq!((of("'b'"), of("'b' + x")), (strings(NO), strings(ANY)));
    let of = |settings: &str, script: &str| {
        let files = [
            ("settings.gradle", "includeBuild 'inc'"),
            ("build.gradle", APP_ROW),
            ("inc/settings.gradle", settings),
            ("inc/build.gradle", ""),
            ("inc/z/build.gradle", script),
        ];
        said(&files, "build.gradle")
    };
    let computed =
        |root: &str| format!("rootProject.name = '{root}'\ninclude 'z'\nproject(':z').name = x\n");
    assert_eq!(of(&computed("r"), "group = 'g'"), ANY);
    assert_eq!(of(&computed("r"), "group = 'h'"), NO);
    assert_eq!(of(&computed("r"), "group = h()"), ANY);
    let task = "group = 'h'\ntask t { group = BasePlugin.BUILD_GROUP }";
    assert_eq!(of(&computed("r"), task), NO);
    assert_eq!(of(&computed("r"), "group = \"${rootProject.group}.x\""), NO);
    // Without a group it has that of the names around it.
    assert_eq!(of(&computed("g"), ""), ANY);
}

/// Which projects a block is for where the settings leave some of them open. By
/// Gradle 7.6, 8.14 and 9.2 for each of those that there can be.
#[test]
fn a_block_can_be_for_each_project_that_is_not_known() {
    let rule = FORCE_5.trim_end();
    let build = |settings: &str, more: &[(&str, &str)], manifest: &str| {
        let mut files = vec![("settings.gradle", settings)];
        files.extend_from_slice(more);
        said(&files, manifest)
    };
    let of_root = |settings: &str, block: &str, folder: &str| {
        let (root, script) = (
            format!("{block} {{ {rule} }}\n"),
            format!("{folder}/build.gradle"),
        );
        build(
            settings,
            &[("build.gradle", &root), (&script, APP_ROW)],
            &script,
        )
    };
    // The one in `q/1` is not `:core`, which is in its own folder.
    let some = "include 'core', 'lib'\nproject(\":x-$v\").projectDir = file(\"q/$v\")\n";
    assert_eq!(of_root(some, "project(':core')", "q/1"), NO);
    assert_eq!(of_root(some, "project(':x-1')", "q/1"), MAYBE);
    assert_eq!(of_root(some, "project(':core')", "core"), YES);
    let below = "include 'a:c'\nproject(':a:c').projectDir = file(\"q/$v\")\n";
    assert_eq!(of_root(below, "project(':a').subprojects", "q/1"), MAYBE);
    assert_eq!(of_root(below, "subprojects", "q/1"), YES);
    // The script in `a` is that of `:b` too.
    let two = "include 'a', 'b'\nproject(':b').projectDir = file('a')\ninclude 'b:c'\n";
    for (block, want) in [
        ("subprojects", MAYBE),
        ("project('c')", MAYBE),
        ("project(':c')", NO),
        ("project(':b:c')", YES),
    ] {
        // `:b:c` is below the new folder of `:b`.
        let script = format!("{block} {{ {rule} }}\n");
        let files = [
            ("a/build.gradle", script.as_str()),
            ("a/c/build.gradle", APP_ROW),
        ];
        assert_eq!(build(two, &files, "a/c/build.gradle"), want, "{block}");
    }
    // Those of another build are none of them.
    let files = [
        ("build.gradle", format!("project(':z') {{ {rule} }}\n")),
        (
            "inc/settings.gradle",
            "rootProject.name = 'i'\ninclude 'z'\nproject(':z').name = x\n".into(),
        ),
        ("inc/z/build.gradle", APP_ROW.into()),
    ];
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (*p, t.as_str())).collect();
    assert_eq!(
        build(
            "includeBuild 'inc'\ninclude 'z'\n",
            &files,
            "inc/z/build.gradle"
        ),
        NO
    );
    // One that has no script counts only where it gets the row.
    let both = format!(
        "configure([project(':lib'), project(':x')]) {{ {} }}\nproject(':x') {{ {rule} }}\n",
        APP_ROW.trim_end()
    );
    let files = [("build.gradle", both.as_str()), ("lib/build.gradle", "")];
    assert_eq!(
        build("include 'x', 'lib'\n", &files, "lib/build.gradle"),
        NO
    );
    // The name of one without a script can be open too.
    let block = "configure(subprojects.findAll { it.name == 'x' })";
    let root = format!(
        "subprojects {{ {} }}\n{block} {{ {rule} }}\n",
        APP_ROW.trim_end()
    );
    let files = [("build.gradle", root.as_str())];
    let settings = "include 'x'\nproject(':x').name = v\n";
    assert_eq!(build(settings, &files, "build.gradle"), MAYBE);
    assert_eq!(build("include 'x'\n", &files, "build.gradle"), YES);
    // `buildSrc` is a build of its own, also where no settings are.
    let root = format!("project(':z') {{ {rule} }}\n");
    let files = [
        ("build.gradle", root.as_str()),
        ("buildSrc/build.gradle", APP_ROW),
    ];
    assert_eq!(said(&files, "buildSrc/build.gradle"), NO);
    // What is said beside a block for one that is not found is as known as ever.
    let open = "include 'core'\nproject(':core').projectDir = file(\"q/$v\")\n";
    let row = APP_ROW.trim_end();
    for (root, want) in [
        (
            format!("project(':core') {{ {row} }}\n"),
            &[" ? force=?"][..],
        ),
        (
            format!("project(':core') {{ dependencies {{ api 'g:b:1' }} }}\n{row}\n"),
            NO,
        ),
        (
            format!("configure([project(':'), project(':core')]) {{ {row} }}\n"),
            NO,
        ),
    ] {
        let files = [("build.gradle", root.as_str()), ("q/1/build.gradle", "")];
        assert_eq!(build(open, &files, "build.gradle"), want, "{root}");
    }
}

/// What a project is taken for where the settings do not say it for certain.
#[test]
fn a_project_that_is_not_known_keeps_the_path_that_it_is_given() {
    let settings = "include 'core', 'b'\nproject(':core').projectDir = file('modules/my-core')\nproject(\":t-$x\").projectDir = y\n";
    let files = [
        ("settings.gradle", settings),
        (
            "build.gradle",
            "allprojects { group = 'g' }\nproject(':core') { dependencies { api 'g:c:1' } }\n",
        ),
        ("modules/my-core/build.gradle", ""),
        ("b/build.gradle", ""),
    ];
    let names: Vec<String> = pubs(&run(&files)).into_iter().map(|p| p.0).collect();
    assert_eq!(names, ["g:b", "g:core"]);
    assert_eq!(
        modules_with(&files, "g:c"),
        ["modules/my-core/build.gradle"]
    );
    let settings =
        "include 'my'\nproject(':my').name = 'core'\nproject(\":t-$x\").projectDir = y\n";
    let files = [
        ("settings.gradle", settings),
        (
            "build.gradle",
            "project(':core') { dependencies { api 'g:c:1' } }\n",
        ),
        ("my/build.gradle", ""),
    ];
    assert_eq!(modules_with(&files, "g:c"), ["my/build.gradle"]);
    // A script in the folder of its path is not the one of `:a`, which is moved.
    let files = [
        (
            "settings.gradle",
            "include 'a', 'b'\nproject(':a').projectDir = file('x')\n",
        ),
        ("build.gradle", "allprojects { group = 'g' }\n"),
        ("a/build.gradle", ""),
        ("b/build.gradle", "dependencies { api project(':a') }"),
        ("x/build.gradle", ""),
    ];
    let out = run(&files);
    let target = &one(&out, "b/build.gradle", "g:a").target;
    let moved = module(&out, "x/build.gradle");
    assert_eq!(*target, Resolution::InternalResolved { module: moved });
}

/// Scripts and plugins that settings apply can name projects too. By Gradle
/// 7.6, 8.14 and 9.2.
#[test]
fn what_settings_apply_can_name_projects() {
    let root = format!(
        "subprojects {{ if (name == 'z') {{ {} }} }}\n",
        FORCE_5.trim_end()
    );
    let app = |settings: &str, more: (&str, &str)| {
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", root.as_str()),
            ("app/build.gradle", APP_ROW),
            more,
        ];
        said(&files, "app/build.gradle")
    };
    let renames = "rootProject.children.each { it.name = 'z' }\n";
    let apply = "include 'app'\napply from: 'gradle/more.gradle'\n";
    for (settings, more, want) in [
        ("include 'app'\n", ("gradle/more.gradle", renames), NO),
        (apply, ("gradle/more.gradle", renames), MAYBE),
        (apply, ("gradle/more.gradle", "include 'lib'\n"), NO),
        (
            apply,
            ("gradle/other.gradle", "include 'lib'\n"),
            &["1.4 ? force=1.5 & force=?"][..],
        ),
        (
            "include 'app'\napply from: \"$rootDir/gradle/more.gradle\"\n",
            ("gradle/more.gradle", "include 'lib'\n"),
            NO,
        ),
        (
            "include 'app'\n",
            ("logic/src/main/groovy/my.settings.gradle", renames),
            MAYBE,
        ),
        (
            "include 'app'\n",
            (
                "logic/src/main/groovy/my.settings.gradle",
                "include 'lib'\n",
            ),
            NO,
        ),
    ] {
        assert_eq!(app(settings, more), want, "{settings} {more:?}");
    }
}

/// An enforced platform in the script of a project whose folder is not known.
#[test]
fn a_platform_in_a_folder_that_is_not_known_may_be_passed_on() {
    let lib = |on: &str| {
        let lib = format!("{APP_ROW}dependencies {{ implementation project('{on}') }}\n");
        let files = [
            (
                "settings.gradle",
                "include 'x', 'w', 'lib'\nproject(':x').projectDir = file(\"q/$y\")\n",
            ),
            (
                "q/1/build.gradle",
                "dependencies { api enforcedPlatform('g:bom:1') }",
            ),
            ("w/build.gradle", ""),
            ("lib/build.gradle", lib.as_str()),
        ];
        said(&files, "lib/build.gradle")
    };
    assert_eq!(lib(":x"), ANY);
    assert_eq!(lib(":w"), NO);
    // There is no such project, and one of that name is another.
    assert_eq!(lib(":q:w"), ANY);
}

/// The scripts whose modules have a row of `g:c`, with a `?` where it is not
/// known that the project has it.
fn rows_of_c(files: &[(&str, &str)]) -> Vec<String> {
    let out = run(files);
    let mut all: Vec<String> = Vec::new();
    for d in out
        .dependencies
        .iter()
        .filter(|d| d.coordinate.name == "g:c")
    {
        let of = |t: &&(ModuleIdx, String, Vec<crate::version::Together>)| {
            t.0 == d.module && t.1 == "g:c"
        };
        let open = out
            .together
            .iter()
            .find(of)
            .is_some_and(|t| t.2 == [crate::version::Together::unknown()]);
        let path = &out.modules[d.module.0 as usize].manifest_path;
        all.push(format!("{path}{}", if open { "?" } else { "" }));
    }
    all.sort();
    all
}

/// The files of a build, with an empty script in each of `folders`.
fn with_scripts<'t>(files: &[(&'t str, &'t str)], scripts: &[&'t str]) -> Vec<(&'t str, &'t str)> {
    let more = scripts.iter().map(|path| (*path, ""));
    files.iter().copied().chain(more).collect()
}

/// A row that rests on what is not known is marked, and one that is known not
/// to be for a project is not listed there. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_row_that_may_be_of_another_project_is_marked() {
    let dep = "dependencies { api 'g:c:1' }";
    let settings = "include 'x-bom'\n['a','b'].each { include \"x-$it\"; project(\":x-$it\").projectDir = file(\"mods/x-$it\") }\n";
    let bom = [
        "mods/x-a/build.gradle",
        "mods/x-b/build.gradle",
        "x-bom/build.gradle",
    ];
    let rows = |settings: &str, root: &str| {
        let files = [("settings.gradle", settings), ("build.gradle", root)];
        rows_of_c(&with_scripts(&files, &bom))
    };
    let both = ["mods/x-a/build.gradle", "mods/x-b/build.gradle"];
    let of = |cond: &str| format!("subprojects {{ if ({cond}) {{ {dep} }} }}\n");
    for cond in [
        "name != 'x-bom'",
        "!name.contains('bom')",
        "!(name in ['x-bom', 'z'])",
        "project.name != 'x-bom'",
        "!name.endsWith('bom')",
    ] {
        assert_eq!(rows(settings, &of(cond)), both, "{cond}");
    }
    // Beside a list that is not known the name stands as it is written.
    let computed = settings.replace("['a','b']", "y");
    let open = ["mods/x-a/build.gradle?", "mods/x-b/build.gradle?"];
    assert_eq!(rows(&computed, &of("name != 'x-bom'")), open);
    // What goes by more than the name may leave out any of them.
    let each = [
        "mods/x-a/build.gradle?",
        "mods/x-b/build.gradle?",
        "x-bom/build.gradle?",
    ];
    for cond in [
        "file('src').exists()",
        "project.file('src').exists()",
        "plugins.hasPlugin('java')",
        "name =~ 'x'",
        "parent.name == 'x'",
        &["name != 'y'"; 60].join(" && "),
    ] {
        assert_eq!(rows(settings, &of(cond)), each, "{cond}");
    }
    let half = of("name != 'x-bom' && y.parent.z");
    assert_eq!(rows(settings, &half), each[..2]);
    // One that is the same for all of them leaves out none.
    let all = [
        "mods/x-a/build.gradle",
        "mods/x-b/build.gradle",
        "x-bom/build.gradle",
    ];
    for cond in [
        "JavaVersion.current().isJava8()",
        "y",
        "y.project.name != 'x-bom'",
        "y.parent.name == 'x'",
        "project.hasProperty('y')",
    ] {
        assert_eq!(rows(settings, &of(cond)), all, "{cond}");
    }
    // A condition in the `dependencies` too, and one with a name for each.
    let inner = "subprojects { dependencies { if (name != 'x-bom') { api 'g:c:1' } } }\n";
    assert_eq!(rows(settings, inner), both);
    let inner =
        "subprojects { p -> if (p.file('src').exists()) { p.dependencies { api 'g:c:1' } } }\n";
    assert_eq!(rows(settings, inner), each);
    // Neither has a name of the script anything to do with the project.
    let own = format!("def file = y\nsubprojects {{ if (file) {{ {dep} }} }}\n");
    assert_eq!(rows(settings, &own), all);
    let own =
        "subprojects { p -> y.each { file -> if (z(file)) { p.dependencies { api 'g:c:1' } } } }\n";
    assert_eq!(rows(settings, own), all);
    // What gets the project can go by it.
    let own = "subprojects { p -> y.each { file -> if (z(p, file)) { p.dependencies { api 'g:c:1' } } } }\n";
    assert_eq!(rows(settings, own), each);
    // Each block is looked at for itself.
    let next = format!(
        "subprojects {{ if (file('x').exists()) {{ dependencies {{ api 'g:b:1' }} }}\n {dep} }}\n"
    );
    assert_eq!(rows(settings, &next), all);
    // `else` is for the others.
    let other = format!("subprojects {{ if (name == 'x-bom') {{ }} else {{ {dep} }} }}\n");
    assert_eq!(rows(settings, &other), both);
    let some =
        format!("configure(subprojects.findAll {{ it.file('src').exists() }}) {{ {dep} }}\n");
    assert_eq!(rows(settings, &some), each);
    // Of a list that is not read it is not known which of them it has, but
    // where there is only one project.
    let list = format!("configure(y) {{ {dep} }}\n");
    assert_eq!(
        rows(settings, &list),
        [
            "build.gradle?",
            "mods/x-a/build.gradle?",
            "mods/x-b/build.gradle?",
            "x-bom/build.gradle?"
        ]
    );
    assert_eq!(rows_of_c(&[("build.gradle", &list)]), ["build.gradle"]);
    // Of a project that is not found.
    let lost = format!("project(':z') {{ {dep} }}\n");
    assert_eq!(
        rows("include y\nproject(\":$y\").projectDir = file(y)\n", &lost),
        [
            "build.gradle?",
            "mods/x-a/build.gradle?",
            "mods/x-b/build.gradle?",
            "x-bom/build.gradle?",
        ]
    );
}

/// A condition on the name of the project in its own script is worked out. By
/// Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_condition_on_the_own_name_is_worked_out() {
    let app = |settings: &str, cond: &str| {
        let row = format!("if ({cond}) {{ dependencies {{ api 'g:c:1' }} }}\n");
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", ""),
            ("app/build.gradle", &row),
        ];
        rows_of_c(&files)
    };
    let include = "include 'app'\n";
    let none: [&str; 0] = [];
    for (cond, want) in [
        ("name == 'app'", &["app/build.gradle"][..]),
        ("project.name == 'app'", &["app/build.gradle"]),
        ("path == ':app'", &["app/build.gradle"]),
        ("name == 'x'", &none),
        ("project.name != 'app'", &none),
        ("path in [':x', ':y']", &none),
        ("name.startsWith('x')", &none),
        ("y", &["app/build.gradle"]),
    ] {
        assert_eq!(app(include, cond), want, "{cond}");
    }
    let unnamed = "include 'app'\nproject(':app').name = y\n";
    assert_eq!(app(unnamed, "name == 'x'"), ["app/build.gradle?"]);
    // A rule goes by it as well, and so does what `else` has.
    let rule = |cond: &str| {
        let text = format!("{APP_ROW}if ({cond}) {{ {} }}\n", FORCE_5.trim_end());
        let files = [
            ("settings.gradle", include),
            ("build.gradle", ""),
            ("app/build.gradle", &text),
        ];
        said(&files, "app/build.gradle")
    };
    assert_eq!(
        (rule("name == 'app'"), rule("name == 'x'")),
        (strings(MAYBE), strings(NO))
    );
    let other = "if (name == 'app') { } else { dependencies { api 'g:c:1' } }\n";
    let files = [("settings.gradle", include), ("app/build.gradle", other)];
    assert!(rows_of_c(&files).is_empty());
}

/// A project that is not below its settings, or has some of its own, goes by
/// the scripts of the build that includes it. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_project_beside_its_settings_has_the_rules_of_its_build() {
    let force = format!(
        "subprojects {{ {} }}\nproject(':dep') {{ dependencies {{ api 'g:c:1' }} }}\n",
        FORCE_5.trim_end()
    );
    let of = |settings: &str, script: &str, more: &[(&str, &str)]| {
        let mut files = vec![
            ("main/settings.gradle", settings),
            ("main/build.gradle", force.as_str()),
            (script, APP_ROW),
        ];
        files.extend_from_slice(more);
        (said(&files, script), rows_of_c(&files))
    };
    let known = |script: &str| (strings(YES), vec![script.to_string()]);
    let beside = "include 'dep'\nproject(':dep').projectDir = file('../node/dep')\n";
    assert_eq!(
        of(beside, "node/dep/build.gradle", &[]),
        known("node/dep/build.gradle")
    );
    assert_eq!(
        of("includeFlat 'dep'\n", "dep/build.gradle", &[]),
        known("dep/build.gradle")
    );
    // With settings of its own, that have no projects or some.
    let own = ("main/dep/settings.gradle", "rootProject.name = 'dep'\n");
    let script = "main/dep/build.gradle";
    assert_eq!(of("include 'dep'\n", script, &[own]), known(script));
    let own = ("main/dep/settings.gradle", "include 'sub'\n");
    let sub = ("main/dep/sub/build.gradle", APP_ROW);
    assert_eq!(of("include 'dep'\n", script, &[own, sub]), known(script));
    let both = "include 'dep', 'dep:sub'\n";
    assert_eq!(of(both, script, &[own, sub]), known(script));
    // What its script says of the projects of its own build is for those.
    let text = format!("{APP_ROW}subprojects {{ {} }}\n", FORCE_5.trim_end());
    let files = [
        ("settings.gradle", "include 'dep'\n"),
        ("build.gradle", ""),
        ("dep/settings.gradle", "include 'sub'\n"),
        ("dep/build.gradle", text.as_str()),
        ("dep/sub/build.gradle", APP_ROW),
    ];
    assert_eq!(said(&files, "dep/sub/build.gradle"), YES);
    assert_eq!(said(&files, "dep/build.gradle"), NO);
    let mut files = files;
    files[3].1 = "subprojects { dependencies { api 'g:c:1' } }\n";
    assert_eq!(rows_of_c(&files), ["dep/sub/build.gradle"]);
    // The properties of the root project count for it.
    let files = [
        ("main/settings.gradle", beside),
        ("main/gradle.properties", "v=1.7\n"),
        ("main/build.gradle", ""),
        ("node/dep/build.gradle", "dependencies { api \"g:a:$v\" }\n"),
    ];
    let out = run(&files);
    assert_eq!(raw(one(&out, "node/dep/build.gradle", "g:a")), Some("1.7"));
}

/// A project that two builds have goes by both of them, where they differ it
/// is not known. By Gradle 7.6, 8.14 and 9.2, one build after the other.
#[test]
fn a_project_of_two_builds_goes_by_both() {
    let rule = format!("subprojects {{ {} }}\n", FORCE_5.trim_end());
    let row = "subprojects { dependencies { api 'g:c:1' } }\n";
    let shared = "include 'dep'\nproject(':dep').projectDir = file('../a/dep')\n";
    let of = |a: &str, b: &str| {
        let files = [
            ("a/settings.gradle", "include 'dep'\n"),
            ("a/build.gradle", a),
            ("a/dep/build.gradle", APP_ROW),
            ("b/settings.gradle", shared),
            ("b/build.gradle", b),
        ];
        (said(&files, "a/dep/build.gradle"), rows_of_c(&files))
    };
    let row_of = vec!["a/dep/build.gradle".to_string()];
    assert_eq!(of("", ""), (strings(NO), vec![]));
    assert_eq!(of(&rule, &rule), (strings(YES), vec![]));
    let differ = ["1.4 & force=1.5 ? ", "1.4 ? "];
    assert_eq!(of(&rule, ""), (strings(&differ), vec![]));
    let other = ["1.4 ? ", "1.4 & force=1.5 ? "];
    assert_eq!(of("", &rule), (strings(&other), vec![]));
    assert_eq!(of(row, "").1, row_of);
    assert_eq!(of("", row).1, row_of);
}

/// One with settings of its own, in a folder that the settings above can put a
/// project in, may be one of theirs.
#[test]
fn a_project_with_settings_can_be_one_of_others() {
    let of = |settings: &str| {
        let root = format!(
            "subprojects {{ {}\n dependencies {{ api 'g:c:1' }} }}\n",
            FORCE_5.trim_end()
        );
        let files = [
            ("settings.gradle", settings),
            ("build.gradle", root.as_str()),
            ("m/x/settings.gradle", ""),
            ("m/x/build.gradle", APP_ROW),
        ];
        (said(&files, "m/x/build.gradle"), rows_of_c(&files))
    };
    let open = (
        strings(&["1.4 ? force=1.5 & force=?"]),
        vec!["m/x/build.gradle?".to_string()],
    );
    let alone = (strings(NO), vec!["build.gradle".to_string()]);
    assert_eq!(of("include \"m:$y\"\n").1, open.1);
    assert_eq!(of("include \"m:$y\"\n").0, ["1.4 & force=1.5 ? force=?"]);
    assert_eq!(
        of("include y\nproject(\":$y\").projectDir = file(\"m/$y\")\n").1,
        open.1
    );
    assert_eq!(of("include 'a'\n"), alone);
    assert_eq!(of("include \"n:$y\"\n"), alone);
}

/// The settings can give the script of a project another name. By Gradle 7.6,
/// 8.14 and 9.2.
#[test]
fn a_script_can_have_the_name_that_the_settings_give_it() {
    let settings = "include 'core', 'lib'\nrootProject.children.each { it.name = 'x-' + it.name\n it.buildFileName = \"${it.name}.gradle\" }\n";
    let root = "project(':x-core') { configurations.all { resolutionStrategy.force 'g:a:1.5' } }\n";
    let files = [
        ("settings.gradle", settings),
        ("build.gradle", root),
        ("core/x-core.gradle", APP_ROW),
        ("core/build.gradle", "dependencies { api 'g:c:1' }\n"),
        ("lib/x-lib.gradle", APP_ROW),
        ("lib/other.gradle", "dependencies { api 'g:c:1' }\n"),
    ];
    assert_eq!(said(&files, "core/x-core.gradle"), YES);
    assert_eq!(said(&files, "lib/x-lib.gradle"), NO);
    assert!(rows_of_c(&files).is_empty());
    let out = run(&files);
    let mut scripts: Vec<&str> = out
        .modules
        .iter()
        .map(|m| m.manifest_path.as_str())
        .collect();
    scripts.sort_unstable();
    assert_eq!(
        scripts,
        ["build.gradle", "core/x-core.gradle", "lib/x-lib.gradle"]
    );
    // There is no such file, and the one that there is stays.
    let files = [
        (
            "settings.gradle",
            "include 'core'\nproject(':core').buildFileName = 'no.gradle'\n",
        ),
        ("core/build.gradle", APP_ROW),
    ];
    assert_eq!(deps(&run(&files), "core/build.gradle", "g:a").len(), 1);
}

/// Scripts that settings apply, and functions that stand above of what they
/// change, give projects their folders. By Gradle 7.6, 8.14 and 9.2.
#[test]
fn a_rule_finds_a_project_that_a_script_or_a_function_moves() {
    let root = format!("project(':core') {{ {} }}\n", FORCE_5.trim_end());
    let renamed = format!("project(':q-core') {{ {} }}\n", FORCE_5.trim_end());
    let moved = "rootProject.children.each { it.projectDir = file(\"mods/$it.name\") }\n";
    let applied = format!("apply from: 'inc.gradle'\n{moved}");
    let above = "def nm(p) { p.name = 'q-' + p.name }\ninclude 'core', 'lib'\nrootProject.children.each { nm(it) }\n";
    for (settings, root, folder) in [
        (applied.as_str(), &root, "mods/core"),
        (above, &renamed, "core"),
    ] {
        let script = format!("{folder}/build.gradle");
        let lib = script.replace("core", "lib");
        let files = [
            ("settings.gradle", settings),
            ("inc.gradle", "include 'core', 'lib'\n"),
            ("build.gradle", root.as_str()),
            (&script, APP_ROW),
            (&lib, APP_ROW),
        ];
        assert_eq!(said(&files, &script), YES, "{settings}");
        assert_eq!(said(&files, &lib), NO, "{settings}");
    }
}

/// An enforced platform reaches only projects of the same build.
#[test]
fn a_platform_stays_in_its_build() {
    let files = [
        ("a/settings.gradle", "include 'x'\n"),
        (
            "a/x/build.gradle",
            "dependencies { api enforcedPlatform('g:p:1') }\n",
        ),
        ("b/settings.gradle", "include 'y'\n"),
        (
            "b/y/build.gradle",
            "dependencies { api 'g:a:1.4'\n api project(':no') }\n",
        ),
        (
            "a/z/build.gradle",
            "dependencies { api 'g:a:1.4'\n api project(':no') }\n",
        ),
    ];
    assert_eq!(said(&files, "b/y/build.gradle"), NO);
    assert_eq!(said(&files, "a/z/build.gradle"), ["1.4 ? force=?"]);
}
