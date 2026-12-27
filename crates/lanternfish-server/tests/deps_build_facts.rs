//! Build facts through the server (design build-facts §6, §9d): the two
//! build-fact tools, the `resolved` field of the other deps tools, and
//! hidden-equals-absent at `(repo, ref)` granularity.
//!
//! A small Maven/Gradle corpus of real git mirrors, built over **every**
//! ref, with:
//! - `m/bom-a` (`org.ex:bom-a:1.0` on main, `2.0` on a `rel2` branch);
//!   `m/bom-b` and `m/bom-c` (`bom-c` manages only `y`); two forks that
//!   publish `org.ex:bom-f:1.0` with different values; a corpus parent
//!   `m/parent`; a self-importing BOM `m/cyc` (a `bom_cycle` module
//!   reason); and a superproject `m/sup` with a gitlink into `m/bom-a`;
//! - consumers: `app1` (bom-a, §9d case 1), `app2` (bom-a then bom-b,
//!   case 2), `app3` (bom-c then bom-b, case 2b), `app4` (the forks, case
//!   3), `app5` (bom-a:2.0, only on the `rel2` ref, case 4), `app6` (the
//!   corpus parent), `app7` (the cycle), `gapp` (a Gradle platform).
//!
//! For each restricted principal, every call (structured content and text,
//! concise and detailed, errors included) on A (full graph,
//! `RefSetVisibility`) equals the same call on R (a graph built from the
//! principal's visible `(repo, ref)` pairs only), and no string that only
//! hidden refs carry appears in an A answer unless the request had it.
//! Positive checks pin the values both sides should give.

#[path = "support/fixture_dir.rs"]
mod fixture_dir;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};

use fixture_dir::fixture_dir;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::CancelToken;
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::deps::DepsDb;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use serde_json::{Value, json};

type Files = &'static [(&'static str, &'static str)];
type Branch = (&'static str, Files);

const BOM_A: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-a</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>1.1.11</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const BOM_A2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-a</artifactId>
  <version>2.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>2.2.22</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const BOM_B: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-b</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>3.3.33</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const BOM_C: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-c</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>y</artifactId>
        <version>7.7.77</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const FORK1: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-f</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>4.4.41</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const FORK2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-f</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>4.4.42</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const PARENT: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>parent</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <properties>
    <x.version>5.5.55</x.version>
  </properties>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>${x.version}</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const CYC: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>bom-cyc</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-cyc</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>x</artifactId>
        <version>6.6.66</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const APP1: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.app</groupId>
  <artifactId>app1</artifactId>
  <version>0.1</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-a</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

const APP2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.app</groupId>
  <artifactId>app2</artifactId>
  <version>0.1</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-a</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-b</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

const APP3: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.app</groupId>
  <artifactId>app3</artifactId>
  <version>0.1</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-c</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-b</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

const APP4: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.app</groupId>
  <artifactId>app4</artifactId>
  <version>0.1</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-f</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

const APP5: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.app</groupId>
  <artifactId>app5</artifactId>
  <version>0.1</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-a</artifactId>
        <version>2.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

const APP6: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>parent</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <artifactId>app6</artifactId>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

const APP7: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.app</groupId>
  <artifactId>app7</artifactId>
  <version>0.1</version>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.ex</groupId>
        <artifactId>bom-cyc</artifactId>
        <version>1.0</version>
        <type>pom</type>
        <scope>import</scope>
      </dependency>
    </dependencies>
  </dependencyManagement>
  <dependencies>
    <dependency>
      <groupId>org.ex</groupId>
      <artifactId>x</artifactId>
    </dependency>
  </dependencies>
</project>
"#;

/// POMs that list what only the module has a version for.
const GRAND: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>grand</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencies>
    <dependency><groupId>org.up</groupId><artifactId>l1</artifactId><scope>runtime</scope></dependency>
    <dependency><groupId>org.up</groupId><artifactId>l2</artifactId></dependency>
  </dependencies>
  <build>
    <plugins>
      <plugin><groupId>org.up</groupId><artifactId>l3</artifactId></plugin>
    </plugins>
  </build>
</project>
"#;

/// Lists one more, below `grand`.
const UPPER: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>grand</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <groupId>org.ex</groupId>
  <artifactId>upper</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencies>
    <dependency><groupId>org.up</groupId><artifactId>l4</artifactId></dependency>
  </dependencies>
</project>
"#;

/// As `UPPER`, and bob sees it.
const MIDDLE: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>grand</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <groupId>org.ex</groupId>
  <artifactId>middle</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencies>
    <dependency><groupId>org.up</groupId><artifactId>l5</artifactId></dependency>
  </dependencies>
</project>
"#;

/// Has a version for all that the parents list.
const APP8: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>upper</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <groupId>org.ex</groupId>
  <artifactId>app8</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency><groupId>org.up</groupId><artifactId>l1</artifactId><version>8.8.81</version></dependency>
      <dependency><groupId>org.up</groupId><artifactId>l2</artifactId><version>8.8.82</version></dependency>
      <dependency><groupId>org.up</groupId><artifactId>l4</artifactId><version>8.8.84</version></dependency>
      <dependency><groupId>org.up</groupId><artifactId>l5</artifactId><version>8.8.85</version></dependency>
    </dependencies>
  </dependencyManagement>
  <build>
    <pluginManagement>
      <plugins>
        <plugin><groupId>org.up</groupId><artifactId>l3</artifactId><version>8.8.83</version></plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
"#;

/// As `APP8`, with a parent that bob sees.
const APP9: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>middle</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <groupId>org.ex</groupId>
  <artifactId>app9</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency><groupId>org.up</groupId><artifactId>l1</artifactId><version>8.8.81</version></dependency>
      <dependency><groupId>org.up</groupId><artifactId>l2</artifactId><version>8.8.82</version></dependency>
      <dependency><groupId>org.up</groupId><artifactId>l4</artifactId><version>8.8.84</version></dependency>
      <dependency><groupId>org.up</groupId><artifactId>l5</artifactId><version>8.8.85</version></dependency>
    </dependencies>
  </dependencyManagement>
  <build>
    <pluginManagement>
      <plugins>
        <plugin><groupId>org.up</groupId><artifactId>l3</artifactId><version>8.8.83</version></plugin>
      </plugins>
    </pluginManagement>
  </build>
</project>
"#;

/// Its parent is known nowhere, and its own BOM has a parent that bob does not
/// see: the scopes are those that the BOM's entries say.
const APP10: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>gone</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <groupId>org.ex</groupId>
  <artifactId>app10</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules><module>own</module></modules>
  <dependencyManagement>
    <dependencies>
      <dependency><groupId>org.ex</groupId><artifactId>own-bom</artifactId><version>1.0</version><type>pom</type><scope>import</scope></dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;
const APP10_BOM: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <parent>
    <groupId>org.ex</groupId>
    <artifactId>grand</artifactId>
    <version>1.0</version>
    <relativePath/>
  </parent>
  <groupId>org.ex</groupId>
  <artifactId>own-bom</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency><groupId>org.own</groupId><artifactId>e1</artifactId><version>${e.version}</version><scope>runtime</scope></dependency>
      <dependency><groupId>org.own</groupId><artifactId>e2</artifactId><version>1.0</version><scope>runtime</scope></dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const GAPP: &str = r#"plugins {
    id 'java-library'
}

dependencies {
    implementation platform('org.ex:bom-a:1.0')
    implementation 'org.ex:x'
    implementation 'org.ex:z:1.2.3'
}
"#;

const KBOM: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>kbom</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.jetbrains.kotlin</groupId>
        <artifactId>kotlin-stdlib</artifactId>
        <version>9.9.91</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

const GBOM: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ex</groupId>
  <artifactId>gbom</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <dependencyManagement>
    <dependencies>
      <dependency>
        <groupId>org.gx</groupId>
        <artifactId>listed</artifactId>
        <version>3.3.73</version>
      </dependency>
      <dependency>
        <groupId>org.gy</groupId>
        <artifactId>locked</artifactId>
        <version>3.3.74</version>
      </dependency>
    </dependencies>
  </dependencyManagement>
</project>
"#;

/// A rule for a group that only the platform has a name of.
const GRULE: &str = r#"plugins {
    id 'java-library'
}

dependencies {
    implementation platform('org.ex:gbom:1.0')
}

configurations.all {
    resolutionStrategy.eachDependency { details ->
        if (details.requested.group == 'org.gx') {
            details.useVersion('3.4.0')
        }
    }
}
"#;

/// A dependency without a version that the platform lists too, and its lock.
const GLOCK: &str = r#"plugins {
    id 'java-library'
}

dependencyLocking {
    lockAllConfigurations()
}

dependencies {
    implementation platform('org.ex:gbom:1.0')
    implementation 'org.gy:locked'
}
"#;
const GLOCK_LOCK: &str = "# lock\norg.gy:locked:3.3.70=compileClasspath,runtimeClasspath\nempty=\n";

/// Used by the three below, which publish `one`, `two` and `three`.
const LN_LIB: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>lib</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
</project>
"#;
/// The module that uses `lib` publishes `one`.
const LN_ONE: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>one</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>lib</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
const LN_ROOT2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>root2</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>core</module>
    <module>api</module>
  </modules>
</project>
"#;
const LN_CORE2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>core2</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>lib</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
/// Publishes `two` and uses the module that uses `lib`.
const LN_TWO: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>two</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>core2</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
const LN_ROOT3: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>root3</artifactId>
  <version>1.0</version>
  <packaging>pom</packaging>
  <modules>
    <module>core</module>
    <module>api</module>
  </modules>
</project>
"#;
const LN_CORE3: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>core3</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>lib</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
/// Publishes `three` and uses nothing.
const LN_THREE: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>three</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
</project>
"#;
const LN_USER1: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>user1</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>one</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
const LN_USER2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>user2</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>two</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
const LN_USER3: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>user3</artifactId>
  <version>1.0</version>
  <packaging>jar</packaging>
  <dependencies>
    <dependency><groupId>org.ln</groupId><artifactId>three</artifactId><version>1.0</version></dependency>
  </dependencies>
</project>
"#;
/// Another repository that publishes the same three.
const LN_FORKS: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>forks</artifactId>
  <version>6.6.61</version>
  <packaging>pom</packaging>
  <modules>
    <module>one</module>
    <module>two</module>
    <module>three</module>
  </modules>
</project>
"#;
const LN_FORK1: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>one</artifactId>
  <version>6.6.61</version>
  <packaging>jar</packaging>
</project>
"#;
const LN_FORK2: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>two</artifactId>
  <version>6.6.61</version>
  <packaging>jar</packaging>
</project>
"#;
const LN_FORK3: &str = r#"<project>
  <modelVersion>4.0.0</modelVersion>
  <groupId>org.ln</groupId>
  <artifactId>three</artifactId>
  <version>6.6.61</version>
  <packaging>jar</packaging>
</project>
"#;

/// A crate and a package that two repositories publish.
const GL_CARGO: &str = r#"[package]
name = "gl"
version = "1.0.0"
edition = "2024"
"#;
const GL_NPM: &str = r#"{
  "name": "gn",
  "version": "1.0.0"
}
"#;
const GL_SRC_CARGO: &str = r#"[package]
name = "gl"
version = "5.5.51"
edition = "2024"
"#;
const GL_SRC_NPM: &str = r#"{
  "name": "gn",
  "version": "5.5.51"
}
"#;
/// Takes both from one of the two, by its URL.
const GL_GIT_CARGO: &str = r#"[package]
name = "gluser"
version = "0.1.0"
edition = "2024"

[dependencies]
gl = { git = "https://h.invalid/m_gl-src.git" }
"#;
const GL_GIT_NPM: &str = r#"{
  "name": "gnuser",
  "version": "0.1.0",
  "dependencies": { "gn": "git+https://h.invalid/m_gl-src.git" }
}
"#;
/// Takes both by name.
const GL_REG_CARGO: &str = r#"[package]
name = "glreg"
version = "0.1.0"
edition = "2024"

[dependencies]
gl = "1.0"
"#;
const GL_REG_NPM: &str = r#"{
  "name": "gnreg",
  "version": "0.1.0",
  "dependencies": { "gn": "^1.0.0" }
}
"#;

/// Names its own repository by URL, for what another branch publishes.
const SELF_CARGO: &str = r#"[package]
name = "selfuser"
version = "0.1.0"
edition = "2024"

[dependencies]
sf = { git = "https://h.invalid/m_self.git" }
"#;
const SELF_NPM: &str = r#"{
  "name": "selfuser",
  "version": "0.1.0",
  "dependencies": { "sn": "git+https://h.invalid/m_self.git" }
}
"#;
const SELF_OTHER_CARGO: &str = r#"[package]
name = "sf"
version = "4.4.47"
edition = "2024"
"#;
const SELF_OTHER_NPM: &str = r#"{
  "name": "sn",
  "version": "4.4.47"
}
"#;

/// A Kotlin-DSL shorthand dependency (a graph row with no direct build
/// fact) next to a platform that manages the same coordinate.
const KAPP: &str = r#"plugins {
    kotlin("jvm")
}

dependencies {
    implementation(platform("org.ex:kbom:1.0"))
    implementation(kotlin("stdlib"))
}
"#;

const SUP_MODULES: &str = r#"[submodule "deps/bom"]
	path = deps/bom
	url = https://h.invalid/m_bom-a.git
"#;

/// `(repo, default branch, [(branch, files)])`. A file body starting with
/// `GITLINK ` is a gitlink to `<repo>@<branch>` of an earlier repo.
const CORPUS: &[(&str, &str, &[Branch])] = &[
    (
        "m/bom-a",
        "main",
        &[
            ("main", &[("pom.xml", BOM_A)]),
            ("rel2", &[("pom.xml", BOM_A2)]),
        ],
    ),
    ("m/bom-b", "main", &[("main", &[("pom.xml", BOM_B)])]),
    ("m/bom-c", "main", &[("main", &[("pom.xml", BOM_C)])]),
    ("m/fork1", "main", &[("main", &[("pom.xml", FORK1)])]),
    ("m/fork2", "main", &[("main", &[("pom.xml", FORK2)])]),
    ("m/parent", "main", &[("main", &[("pom.xml", PARENT)])]),
    ("m/cyc", "main", &[("main", &[("pom.xml", CYC)])]),
    ("m/app1", "main", &[("main", &[("pom.xml", APP1)])]),
    ("m/app2", "main", &[("main", &[("pom.xml", APP2)])]),
    ("m/app3", "main", &[("main", &[("pom.xml", APP3)])]),
    ("m/app4", "main", &[("main", &[("pom.xml", APP4)])]),
    ("m/app5", "main", &[("main", &[("pom.xml", APP5)])]),
    ("m/app6", "main", &[("main", &[("pom.xml", APP6)])]),
    ("m/app7", "main", &[("main", &[("pom.xml", APP7)])]),
    ("m/grand", "main", &[("main", &[("pom.xml", GRAND)])]),
    ("m/upper", "main", &[("main", &[("pom.xml", UPPER)])]),
    ("m/middle", "main", &[("main", &[("pom.xml", MIDDLE)])]),
    ("m/app8", "main", &[("main", &[("pom.xml", APP8)])]),
    (
        "m/app10",
        "main",
        &[("main", &[("pom.xml", APP10), ("own/pom.xml", APP10_BOM)])],
    ),
    ("m/app9", "main", &[("main", &[("pom.xml", APP9)])]),
    ("m/gapp", "main", &[("main", &[("build.gradle", GAPP)])]),
    ("m/gbom", "main", &[("main", &[("pom.xml", GBOM)])]),
    ("m/grule", "main", &[("main", &[("build.gradle", GRULE)])]),
    (
        "m/glock",
        "main",
        &[(
            "main",
            &[("build.gradle", GLOCK), ("gradle.lockfile", GLOCK_LOCK)],
        )],
    ),
    ("m/ln-lib", "main", &[("main", &[("pom.xml", LN_LIB)])]),
    ("m/ln-one", "main", &[("main", &[("pom.xml", LN_ONE)])]),
    (
        "m/ln-two",
        "main",
        &[(
            "main",
            &[
                ("pom.xml", LN_ROOT2),
                ("core/pom.xml", LN_CORE2),
                ("api/pom.xml", LN_TWO),
            ],
        )],
    ),
    (
        "m/ln-three",
        "main",
        &[(
            "main",
            &[
                ("pom.xml", LN_ROOT3),
                ("core/pom.xml", LN_CORE3),
                ("api/pom.xml", LN_THREE),
            ],
        )],
    ),
    ("m/ln-user1", "main", &[("main", &[("pom.xml", LN_USER1)])]),
    ("m/ln-user2", "main", &[("main", &[("pom.xml", LN_USER2)])]),
    ("m/ln-user3", "main", &[("main", &[("pom.xml", LN_USER3)])]),
    (
        "m/ln-forks",
        "main",
        &[(
            "main",
            &[
                ("pom.xml", LN_FORKS),
                ("one/pom.xml", LN_FORK1),
                ("two/pom.xml", LN_FORK2),
                ("three/pom.xml", LN_FORK3),
            ],
        )],
    ),
    (
        "m/gl-pub",
        "main",
        &[(
            "main",
            &[("Cargo.toml", GL_CARGO), ("package.json", GL_NPM)],
        )],
    ),
    (
        "m/gl-src",
        "main",
        &[(
            "main",
            &[("Cargo.toml", GL_SRC_CARGO), ("package.json", GL_SRC_NPM)],
        )],
    ),
    (
        "m/gl-git",
        "main",
        &[(
            "main",
            &[("Cargo.toml", GL_GIT_CARGO), ("package.json", GL_GIT_NPM)],
        )],
    ),
    (
        "m/gl-reg",
        "main",
        &[(
            "main",
            &[("Cargo.toml", GL_REG_CARGO), ("package.json", GL_REG_NPM)],
        )],
    ),
    (
        "m/self",
        "main",
        &[
            (
                "main",
                &[("Cargo.toml", SELF_CARGO), ("package.json", SELF_NPM)],
            ),
            (
                "selfrel",
                &[
                    ("Cargo.toml", SELF_OTHER_CARGO),
                    ("package.json", SELF_OTHER_NPM),
                ],
            ),
        ],
    ),
    ("m/kbom", "main", &[("main", &[("pom.xml", KBOM)])]),
    ("m/kapp", "main", &[("main", &[("build.gradle.kts", KAPP)])]),
    (
        "m/sup",
        "main",
        &[
            (
                "main",
                &[
                    (".gitmodules", SUP_MODULES),
                    ("deps/bom", "GITLINK m/bom-a main"),
                ],
            ),
            (
                "pinrel",
                &[
                    (".gitmodules", SUP_MODULES),
                    ("deps/bom", "GITLINK m/bom-a rel2"),
                ],
            ),
        ],
    ),
];

/// bob: every publisher but bom-b and fork1 hidden; sees every consumer.
const BOB: &[&str] = &[
    "m/*",
    "!m/bom-a",
    "!m/bom-c",
    "!m/fork2",
    "!m/parent",
    "!m/cyc",
    "!m/kbom",
    "!m/gbom",
    "!m/ln-forks",
    "!m/gl-src",
    "!m/grand",
    "!m/upper",
];
fn bob_sees(repo: &str, _rf: &str) -> bool {
    !matches!(
        repo,
        "m/bom-a"
            | "m/bom-c"
            | "m/fork2"
            | "m/parent"
            | "m/cyc"
            | "m/kbom"
            | "m/gbom"
            | "m/ln-forks"
            | "m/gl-src"
            | "m/grand"
            | "m/upper"
    )
}
const BOB_TAINT: &[&str] = &[
    "1.1.11",
    "2.2.22",
    "7.7.77",
    "4.4.42",
    "5.5.55",
    "6.6.66",
    "m/bom-a",
    "m/bom-c",
    "m/fork2",
    "m/parent",
    "m/cyc",
    "bom_cycle",
    "rel2",
    "9.9.91",
    "m/kbom",
    "m/gbom",
    "3.3.73",
    "m/gl-src",
    "5.5.51",
    "m/ln-forks",
    "6.6.61",
    "3.3.74",
    "org.gx:listed",
    "m/grand",
    "m/upper",
];

/// carol: only bom-a's rel2 branch, fork1, sup's pinrel branch and self's
/// selfrel branch hidden.
const CAROL: &[&str] = &[
    "m/*",
    "!m/bom-a@refs/heads/rel2",
    "!m/fork1",
    "!m/sup@refs/heads/pinrel",
    "!m/self@refs/heads/selfrel",
];
fn carol_sees(repo: &str, rf: &str) -> bool {
    !((repo == "m/bom-a" && rf == "refs/heads/rel2")
        || repo == "m/fork1"
        || (repo == "m/sup" && rf == "refs/heads/pinrel")
        || (repo == "m/self" && rf == "refs/heads/selfrel"))
}
const CAROL_TAINT: &[&str] = &[
    "2.2.22", "4.4.41", "m/fork1", "rel2", "pinrel", "selfrel", "4.4.47",
];

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "maintenance.auto=false",
            "-c",
            "gc.auto=0",
            "-c",
            "gc.autoDetach=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn make_corpus(root: &Path) -> Manifest {
    let mut repos = Vec::new();
    let mut works: HashMap<&str, PathBuf> = HashMap::new();
    for (id, default, branches) in CORPUS {
        let name = id.replace('/', "_");
        let work = root.join("work").join(&name);
        std::fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "-q"]);
        for (branch, files) in *branches {
            git(&work, &["checkout", "-q", "--orphan", branch]);
            let _ = Command::new("git")
                .current_dir(&work)
                .args(["rm", "-rq", "--cached", "."])
                .output();
            for entry in std::fs::read_dir(&work).unwrap() {
                let p = entry.unwrap().path();
                if p.file_name().is_some_and(|n| n != ".git") {
                    if p.is_dir() {
                        std::fs::remove_dir_all(&p).unwrap();
                    } else {
                        std::fs::remove_file(&p).unwrap();
                    }
                }
            }
            let mut links = Vec::new();
            for (path, body) in *files {
                if let Some(spec) = body.strip_prefix("GITLINK ") {
                    let (repo, br) = spec.split_once(' ').unwrap();
                    let sha = git(&works[repo], &["rev-parse", &format!("refs/heads/{br}")]);
                    links.push((path.to_string(), sha));
                    continue;
                }
                let f = work.join(path);
                std::fs::create_dir_all(f.parent().unwrap()).unwrap();
                std::fs::write(&f, body).unwrap();
            }
            git(&work, &["add", "-A"]);
            for (path, sha) in links {
                git(
                    &work,
                    &[
                        "update-index",
                        "--add",
                        "--cacheinfo",
                        &format!("160000,{sha},{path}"),
                    ],
                );
            }
            git(&work, &["commit", "-qm", branch]);
        }
        works.insert(id, work.clone());
        let mirror = root.join(format!("{name}.git"));
        git(
            root,
            &[
                "clone",
                "-q",
                "--mirror",
                work.to_str().unwrap(),
                mirror.to_str().unwrap(),
            ],
        );
        git(
            &mirror,
            &["symbolic-ref", "HEAD", &format!("refs/heads/{default}")],
        );
        let mut refs: Vec<RefEntry> = branches
            .iter()
            .map(|(b, _)| {
                let full = format!("refs/heads/{b}");
                RefEntry {
                    commit: git(&mirror, &["rev-parse", &full]),
                    root_tree: git(&mirror, &["rev-parse", &format!("{full}^{{tree}}")]),
                    name: full,
                }
            })
            .collect();
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        repos.push(RepoEntry {
            repo_id: id.to_string(),
            host: "h".into(),
            clone_url: format!("https://h.invalid/{name}.git"),
            mirror_path: mirror,
            hash_algo: HashAlgo::default(),
            default_branch: format!("refs/heads/{default}"),
            refs,
        });
    }
    let m = Manifest {
        format_version: 1,
        tier: "bffix".into(),
        repos,
    };
    m.validate().unwrap();
    m
}

fn t0() -> std::time::SystemTime {
    ManualClock::fixed().now()
}

fn restrict(m: &Manifest, keep: fn(&str, &str) -> bool) -> Manifest {
    let mut r = m.clone();
    for repo in &mut r.repos {
        let id = repo.repo_id.clone();
        repo.refs.retain(|rf| keep(&id, &rf.name));
    }
    r.repos.retain(|repo| !repo.refs.is_empty());
    r.validate().unwrap();
    r
}

fn build_index(m: &Manifest, dir: &Path) -> Arc<dyn IndexSnapshot> {
    std::fs::create_dir_all(dir).unwrap();
    SpikeEngine::legacy_d2().index(m, dir).unwrap();
    Arc::new(SpikeSnapshot::open(m, dir, 1).unwrap())
}

/// A graph with build facts and submodule pins over every pinned ref of
/// `m`, as `lanternfish-deps build --all-refs` writes it.
fn build_graph(m: &Manifest, path: &Path) -> PathBuf {
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        m,
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut cache),
        |_| {},
    )
    .unwrap();
    let resolved = lanternfish_deps::resolve::resolve(&mut corpus);
    lanternfish_deps::store::write_with(path, &corpus, &resolved, &[], Some(m)).unwrap();
    path.to_path_buf()
}

struct Side {
    snap: Arc<dyn IndexSnapshot>,
    graph: PathBuf,
}

/// The corpus, and each side built the first time a test reads it (R41):
/// under nextest every test is a process of its own, and only the two
/// oracle tests read a restricted side, each its own. A side is never
/// written after it is built.
struct Fixture {
    dir: PathBuf,
    m: Manifest,
    full: OnceLock<Side>,
    bob: OnceLock<Side>,
    carol: OnceLock<Side>,
}

impl Fixture {
    fn side(&self, m: &Manifest, name: &str) -> Side {
        Side {
            snap: build_index(m, &self.dir.join(format!("idx-{name}"))),
            graph: build_graph(m, &self.dir.join(format!("{name}.db"))),
        }
    }

    fn full(&self) -> &Side {
        self.full.get_or_init(|| self.side(&self.m, "full"))
    }

    fn bob(&self) -> &Side {
        self.bob
            .get_or_init(|| self.side(&restrict(&self.m, bob_sees), "bob"))
    }

    fn carol(&self) -> &Side {
        self.carol
            .get_or_init(|| self.side(&restrict(&self.m, carol_sees), "carol"))
    }
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dir();
        Fixture {
            m: make_corpus(&dir.join("mirrors")),
            dir,
            full: OnceLock::new(),
            bob: OnceLock::new(),
            carol: OnceLock::new(),
        }
    })
}

fn core(side: &Side, vis: Arc<dyn Visibility>) -> Core {
    let deps = Some(DepsDb::open(&side.graph).unwrap());
    Core::with_config(
        Arc::new(StaticSource::new(side.snap.clone())),
        vis,
        Arc::new(ManualClock::fixed()),
        CoreConfig {
            toolset: Toolset::new(Arm::DepsWhere, deps).unwrap(),
            ..Default::default()
        },
    )
}

fn restricted_core(side: &Side, rules: &[(&str, &[&str])]) -> Core {
    let vis = RefSetVisibility::from_rules(rules.iter().copied(), t0()).unwrap();
    core(side, Arc::new(vis))
}

fn open_core(side: &Side) -> Core {
    core(side, Arc::new(AllVisible::new(t0())))
}

fn answer(core: &Core, p: &Principal, tool: &str, args: &Value) -> Value {
    match tools::call(core, p, tool, args, CancelToken::new()) {
        Ok(o) => json!({"ok": o.structured, "text": o.text}),
        Err(e) => json!({"err": e.to_json(), "text": tools::error_text(&e)}),
    }
}

fn normalize(answers: &[Value]) -> Vec<String> {
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut tokens: Vec<String> = Vec::new();
    for a in answers {
        if let Some(t) = a["ok"]["snapshot"].as_str()
            && !seen.contains_key(t)
        {
            seen.insert(t.to_string(), seen.len());
            tokens.push(t.to_string());
        }
    }
    answers
        .iter()
        .map(|a| {
            let mut s = a.to_string();
            for (i, t) in tokens.iter().enumerate() {
                s = s.replace(t.as_str(), &format!("<snapshot {i}>"));
            }
            s
        })
        .collect()
}

/// Every deps tool on every repo and coordinate, concise and detailed.
fn battery() -> Vec<(&'static str, Value)> {
    let mut base: Vec<(&'static str, Value)> = Vec::new();
    let repos: Vec<&str> = CORPUS
        .iter()
        .map(|(r, _, _)| *r)
        .chain(["m/nope"])
        .collect();
    for r in &repos {
        base.push(("lf_deps_build_facts", json!({"repo": r})));
        base.push((
            "lf_deps_build_facts",
            json!({"repo": r, "include_lock_only": true, "include_nonprimary": true}),
        ));
        base.push(("lf_deps_dependencies", json!({"repo": r})));
        base.push((
            "lf_deps_dependencies",
            json!({"repo": r, "include_internal": true}),
        ));
        base.push(("lf_deps_publishes", json!({"repo": r})));
        base.push(("lf_deps_impact", json!({"repo": r, "include_test": true})));
    }
    for (r, rf) in [
        ("m/bom-a", "rel2"),
        ("m/bom-a", "refs/heads/rel2"),
        ("m/bom-a", "main"),
        ("m/sup", "pinrel"),
        ("m/sup", "nope"),
        ("m/app1", "HEAD"),
    ] {
        base.push(("lf_deps_build_facts", json!({"repo": r, "ref": rf})));
    }
    for (r, m) in [
        ("m/app2", "pom.xml"),
        ("m/sup", "deps/bom"),
        ("m/gapp", "build.gradle"),
    ] {
        base.push(("lf_deps_build_facts", json!({"repo": r, "module": m})));
    }
    base.push((
        "lf_deps_build_facts",
        json!({"repo": "m/app2", "coordinate": "maven:org.ex:x", "scope": "compile"}),
    ));
    for c in [
        "maven:org.ex:x",
        "maven:org.ex:y",
        "maven:org.ex:z",
        "maven:org.ex:bom-a",
        "maven:org.ex:bom-f",
        "maven:org.ex:nope",
        "maven:org.gx:listed",
        "maven:org.gy:locked",
        "maven:org.ln:lib",
        "maven:org.ln:one",
        "maven:org.ln:two",
        "maven:org.ln:three",
        "cargo:gl",
        "npm:gn",
        "cargo:sf",
        "npm:sn",
        "maven:org.up:l1",
        "maven:org.up:l2",
        "maven:org.up:l3",
        "maven:org.up:l4",
        "maven:org.up:l5",
        "maven:org.jetbrains.kotlin:kotlin-stdlib",
    ] {
        base.push(("lf_deps_dependents", json!({"coordinate": c})));
        base.push((
            "lf_deps_dependents",
            json!({"coordinate": c, "include_transitive": true, "include_nonprimary": true}),
        ));
        base.push(("lf_deps_resolve", json!({"coordinate": c})));
        base.push(("lf_deps_resolved_versions", json!({"coordinate": c})));
        base.push((
            "lf_deps_resolved_versions",
            json!({"coordinate": c, "range": "[2.0,)"}),
        ));
        base.push((
            "lf_deps_resolved_versions",
            json!({"coordinate": c, "range": "[2.0,)", "outside": false, "group_by": "repo"}),
        ));
        base.push((
            "lf_deps_resolved_versions",
            json!({"coordinate": c, "refs": ["refs/heads/*"], "limit": 2}),
        ));
    }
    base.push((
        "lf_deps_dependents",
        json!({"coordinate": "maven:org.ex:x", "version_range": "[2.0,)"}),
    ));
    base.push((
        "lf_deps_resolved_versions",
        json!({"coordinate": "maven:org.ex:x", "refs": ["rel2", "pinrel"]}),
    ));
    for (t, a) in [
        ("lf_deps_build_facts", json!({})),
        (
            "lf_deps_build_facts",
            json!({"repo": "m/app1", "scope": "nope"}),
        ),
        ("lf_deps_build_facts", json!({"repo": "m/app1", "limit": 0})),
        (
            "lf_deps_build_facts",
            json!({"repo": "m/app1", "coordinate": "x"}),
        ),
        ("lf_deps_build_facts", json!({"repo": "m/app1", "bogus": 1})),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:org.ex:x", "range": "~~~"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:org.ex:x", "group_by": "size"}),
        ),
        (
            "lf_deps_resolved_versions",
            json!({"coordinate": "maven:org.ex:x", "refs": ["refs/heads/["]}),
        ),
    ] {
        base.push((t, a));
    }
    for repo in ["m/app8", "m/app9"] {
        for n in 1..=5 {
            let subject = json!({"coordinate": format!("maven:org.up:l{n}"), "range": "[1.0,9.0)"});
            let kinds = ["resolved_version_in_range", "depends_on"];
            let claims = kinds.map(|k| json!({"kind": k, "repo": repo, "subject": subject}));
            base.push(("verify_claims", json!({"claims": claims})));
        }
    }
    for scope in ["runtime", "compile"] {
        for limit in [1, 50] {
            let mut of = vec![(
                "lf_deps_build_facts",
                json!({"repo": "m/app10", "scope": scope, "limit": limit}),
            )];
            for c in ["maven:org.own:e1", "maven:org.own:e2"] {
                of.push((
                    "lf_deps_build_facts",
                    json!({"repo": "m/app10", "coordinate": c, "scope": scope, "limit": limit}),
                ));
                of.push((
                    "lf_deps_resolved_versions",
                    json!({"coordinate": c, "scope": scope, "limit": limit}),
                ));
            }
            base.extend(of);
        }
    }
    let subject = json!({"coordinate": "maven:org.own:e1", "range": "[1.0,9.0)"});
    let kinds = ["resolved_version_in_range", "depends_on"];
    let claims = kinds.map(|k| json!({"kind": k, "repo": "m/app10", "subject": subject}));
    base.push(("verify_claims", json!({"claims": claims})));
    let mut v = Vec::with_capacity(base.len() * 2);
    for (t, a) in base {
        let mut d = a.clone();
        if let Some(o) = d.as_object_mut() {
            o.insert("response_format".into(), json!("detailed"));
        }
        v.push((t, a));
        v.push((t, d));
    }
    v
}

fn taint_scan(who: &str, answers: &[Value], calls: &[(&str, Value)], taint: &[&str]) {
    for ((tool, args), a) in calls.iter().zip(answers) {
        let req = args.to_string();
        let body = a.to_string();
        for t in taint {
            if req.contains(t) {
                continue;
            }
            assert!(
                !body.contains(t),
                "{who}: {tool} {args} leaks {t:?}:\n{body}"
            );
        }
    }
}

fn run(core: &Core, p: &Principal, calls: &[(&str, Value)]) -> Vec<Value> {
    calls.iter().map(|(t, a)| answer(core, p, t, a)).collect()
}

fn oracle_case(who: &str, rules: &'static [&'static str], r_side: &Side, taint: &[&str]) {
    let f = fixture();
    let a = restricted_core(f.full(), &[(who, rules), ("alice", &["m/*"])]);
    let r = open_core(r_side);
    let p = Principal::user(who);
    let calls = battery();
    let _ = run(&a, &Principal::user("alice"), &calls);
    let on_a = run(&a, &p, &calls);
    let on_r = run(&r, &p, &calls);
    let (na, nr) = (normalize(&on_a), normalize(&on_r));
    for (i, ((tool, args), (x, y))) in calls.iter().zip(na.iter().zip(&nr)).enumerate() {
        assert_eq!(
            x, y,
            "{who}: call {i} {tool} {args} differs from the oracle"
        );
    }
    taint_scan(who, &on_a, &calls, taint);
}

#[test]
fn bob_reads_hidden_publishers_as_absent_ones() {
    oracle_case("bob", BOB, fixture().bob(), BOB_TAINT);
}

#[test]
fn carol_reads_hidden_refs_as_absent_ones() {
    oracle_case("carol", CAROL, fixture().carol(), CAROL_TAINT);
}

/// Build facts without a ref are those of the default branch. For who does not
/// see that branch there are none, and the answer names the refs they see; a
/// repository of which they see nothing is an unknown one.
#[test]
fn build_facts_without_a_ref_name_only_refs_that_are_seen() {
    let rules = ["m/bom-a@refs/heads/rel2", "m/self@refs/heads/main"];
    let c = restricted_core(fixture().full(), &[("dave", &rules)]);
    let ask = |args: Value| answer(&c, &Principal::user("dave"), "lf_deps_build_facts", &args);
    let got = ask(json!({"repo": "m/bom-a"}));
    assert_eq!(got["err"]["error"]["code"], "unknown_ref", "{got}");
    assert!(got.to_string().contains("refs/heads/rel2"), "{got}");
    assert!(!got.to_string().contains("main"), "{got}");
    let got = ask(json!({"repo": "m/bom-a", "ref": "rel2"}));
    assert_eq!(got["ok"]["results"]["ref"], "refs/heads/rel2", "{got}");
    // One branch of two is seen, and it is the default.
    let got = ask(json!({"repo": "m/self"}));
    assert_eq!(got["ok"]["results"]["ref"], "refs/heads/main", "{got}");
    assert!(!got.to_string().contains("selfrel"), "{got}");
    let absent = ask(json!({"repo": "m/nope"}));
    let hidden = ask(json!({"repo": "m/sup"}));
    assert!(absent["err"].is_object(), "{absent}");
    assert_eq!(
        hidden.to_string().replace("m/sup", "m/nope"),
        absent.to_string()
    );
}

/// Every edge `lf_deps_dependents` lists (transitive included, every ref)
/// is a row of `lf_deps_resolved_versions` over the same refs, for `who`.
fn every_dependent_is_a_row(core: &Core, who: &str, coordinate: &str) {
    let p = Principal::user(who);
    let deps = answer(
        core,
        &p,
        "lf_deps_dependents",
        &json!({"coordinate": coordinate, "include_transitive": true, "limit": 200}),
    );
    let all = answer(
        core,
        &p,
        "lf_deps_resolved_versions",
        &json!({"coordinate": coordinate, "refs": ["refs/heads/**"], "limit": 200}),
    );
    let rows: Vec<(String, String)> = all["ok"]["results"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .chain(all["ok"]["results"]["unresolved"].as_array().unwrap())
        .map(|r| {
            (
                r["repo"].as_str().unwrap().to_string(),
                r["module"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    for e in deps["ok"]["results"]["results"].as_array().unwrap() {
        let k = (
            e["repo"].as_str().unwrap().to_string(),
            e["module"].as_str().unwrap().to_string(),
        );
        assert!(
            rows.contains(&k),
            "{who}: {k:?} not in resolved_versions: {all}"
        );
    }
}

#[test]
fn every_dependent_is_a_resolved_versions_row_for_every_principal() {
    let f = fixture();
    let a = restricted_core(
        f.full(),
        &[("bob", BOB), ("carol", CAROL), ("alice", &["m/*"])],
    );
    for who in ["alice", "bob", "carol"] {
        for c in [
            "maven:org.ex:x",
            "maven:org.ex:z",
            "maven:org.jetbrains.kotlin:kotlin-stdlib",
        ] {
            every_dependent_is_a_row(&a, who, c);
        }
    }
    // The planted case: a kotlin("stdlib") row next to a hidden platform
    // that manages it is still a row for bob.
    let bob = answer(
        &a,
        &Principal::user("bob"),
        "lf_deps_resolved_versions",
        &json!({"coordinate": "maven:org.jetbrains.kotlin:kotlin-stdlib"}),
    );
    assert!(bob["ok"].to_string().contains("m/kapp"), "{bob}");
}

/// The build value of `org.ex:x` in `repo`'s facts, as `(value, kind,
/// reason)`.
fn x_of(core: &Core, who: &str, repo: &str) -> (Value, Value, Value) {
    let a = answer(
        core,
        &Principal::user(who),
        "lf_deps_build_facts",
        &json!({"repo": repo, "coordinate": "maven:org.ex:x"}),
    );
    let rows = a["ok"]["results"]["results"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let b = rows
        .iter()
        .find(|r| r["role"] == json!("direct"))
        .map(|r| r["build"].clone())
        .unwrap_or_else(|| panic!("{who} {repo}: no direct fact: {a}"));
    (b["value"].clone(), b["kind"].clone(), b["reason"].clone())
}

#[test]
fn values_for_a_principal_who_sees_everything() {
    let a = open_core(fixture().full());
    let want = [
        ("m/app1", json!("1.1.11")),
        ("m/app2", json!("1.1.11")),
        ("m/app3", json!("3.3.33")),
        ("m/app6", json!("5.5.55")),
    ];
    for (repo, v) in want {
        let (got, kind, _) = x_of(&a, "alice", repo);
        assert_eq!((got, kind), (v, json!("exact")), "{repo}");
    }
    // Two forks publish bom-f:1.0 with different values.
    let (v, k, reason) = x_of(&a, "alice", "m/app4");
    assert_eq!(
        (v, k, reason),
        (Value::Null, json!("unresolved"), json!("ambiguous_source"))
    );
    // bom-a:2.0 lives on a non-default ref of a visible repo.
    let (v, _, _) = x_of(&a, "alice", "m/app5");
    assert_eq!(v, json!("2.2.22"));
    // A cycle through a corpus BOM is a module reason.
    let f7 = answer(
        &a,
        &Principal::user("alice"),
        "lf_deps_build_facts",
        &json!({"repo": "m/app7"}),
    );
    assert!(f7["ok"].to_string().contains("bom_cycle"), "{f7}");
    // The Gradle platform gives a lower bound only.
    let g = answer(
        &a,
        &Principal::user("alice"),
        "lf_deps_build_facts",
        &json!({"repo": "m/gapp", "coordinate": "maven:org.ex:x"}),
    );
    assert!(g["text"].as_str().unwrap().contains(">=1.1.11"), "{g}");
    // resolved_versions: outside [2.0,) lists every row below it and keeps
    // the unresolved one.
    let rv = answer(
        &a,
        &Principal::user("alice"),
        "lf_deps_resolved_versions",
        &json!({"coordinate": "maven:org.ex:x", "range": "[2.0,)"}),
    );
    let ok = &rv["ok"];
    assert_eq!(ok["complete"], json!(false), "{rv}");
    assert!(
        ok["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == json!("unresolved_version")
                && s["scope"]["repo"] == json!("m/app4")),
        "{rv}"
    );
    let res = &ok["results"]["results"];
    let repos: Vec<&str> = res
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["repo"].as_str().unwrap())
        .collect();
    for want in ["m/app1", "m/app2"] {
        assert!(repos.contains(&want), "{want} missing: {rv}");
    }
    // The Gradle lower bound straddles R: a flagged maybe, never dropped.
    assert!(
        res.as_array()
            .unwrap()
            .iter()
            .any(|r| r["repo"] == json!("m/gapp") && r["bucket"] == json!("maybe")),
        "{rv}"
    );
    every_dependent_is_a_row(&a, "alice", "maven:org.ex:x");
    // The submodule pin of sup@main is the commit bom-a's main points at.
    let sup = answer(
        &a,
        &Principal::user("alice"),
        "lf_deps_build_facts",
        &json!({"repo": "m/sup"}),
    );
    assert!(sup["text"].as_str().unwrap().contains("pin "), "{sup}");
}

#[test]
fn values_for_restricted_principals() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("bob", BOB), ("carol", CAROL)]);
    // Case 1: the only BOM supplying x is hidden.
    let (v, k, r) = x_of(&a, "bob", "m/app1");
    assert_eq!(
        (v, k, r),
        (
            Value::Null,
            json!("unresolved"),
            json!("external_bom org.ex:bom-a:1.0")
        )
    );
    // Case 2: the higher-precedence BOM is hidden: never the lower one's
    // value.
    let (_, _, r) = x_of(&a, "bob", "m/app2");
    assert_eq!(r, json!("external_bom org.ex:bom-a:1.0"));
    // Case 2b: a hidden BOM that does not manage x still stops the walk.
    let (_, _, r) = x_of(&a, "bob", "m/app3");
    assert_eq!(r, json!("external_bom org.ex:bom-c:1.0"));
    // Case 3: one fork hidden: the visible one's value, not ambiguous.
    let (v, _, _) = x_of(&a, "bob", "m/app4");
    assert_eq!(v, json!("4.4.41"));
    let (v, _, _) = x_of(&a, "carol", "m/app4");
    assert_eq!(v, json!("4.4.42"));
    // Case 4: the matching BOM version only on a hidden ref.
    let (_, _, r) = x_of(&a, "carol", "m/app5");
    assert_eq!(r, json!("external_bom org.ex:bom-a:2.0"));
    // A hidden corpus parent reads as an external one.
    let (_, _, r) = x_of(&a, "bob", "m/app6");
    assert_eq!(r, json!("external_parent org.ex:parent:1.0"));
    // Carol sees the rest.
    let (v, _, _) = x_of(&a, "carol", "m/app2");
    assert_eq!(v, json!("1.1.11"));
}

/// What a parent lists without a version is a row for who sees that parent
/// and the POMs between, and for nobody else.
#[test]
fn what_a_parent_lists_is_a_row_for_who_sees_the_parent() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("bob", BOB)]);
    let listed = |who: &str, repo: &str| -> Vec<String> {
        let args = json!({"repo": repo, "limit": 200});
        let all = answer(&a, &Principal::user(who), "lf_deps_build_facts", &args);
        let rows = all["ok"]["results"]["results"].as_array().unwrap().clone();
        let direct = rows.iter().filter(|r| r["role"] == json!("direct"));
        let mut names: Vec<String> = direct
            .map(|r| r["coordinate"].as_str().unwrap().to_string())
            .collect();
        names.sort();
        names
    };
    let of =
        |all: &[u32]| -> Vec<String> { all.iter().map(|n| format!("maven:org.up:l{n}")).collect() };
    assert_eq!(listed("alice", "m/app8"), of(&[1, 2, 3, 4]));
    assert_eq!(listed("alice", "m/app9"), of(&[1, 2, 3, 5]));
    assert_eq!(listed("bob", "m/app8"), of(&[]));
    assert_eq!(listed("bob", "m/app9"), of(&[5]));
}

/// A scope is found by who does not see the parent of the BOM as well.
#[test]
fn a_scope_filter_finds_the_entry_of_an_own_bom() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("bob", BOB)]);
    for who in ["alice", "bob"] {
        for (scope, first, total) in [
            ("runtime", Some("maven:org.own:e1"), 2),
            ("compile", None, 0),
        ] {
            let args = json!({"repo": "m/app10", "module": "pom.xml", "scope": scope, "limit": 1});
            let all = answer(&a, &Principal::user(who), "lf_deps_build_facts", &args);
            let out = &all["ok"]["results"];
            assert_eq!(out["total"], json!(total), "{who} {scope}: {all}");
            let row = &out["results"][0]["coordinate"];
            assert_eq!(row.as_str(), first, "{who} {scope}: {all}");
        }
    }
}

/// A rule for a group shows what a platform lists to who sees the platform.
#[test]
fn a_rule_for_a_group_is_a_row_for_who_sees_the_platform() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("bob", BOB)]);
    for (who, there) in [("alice", true), ("bob", false)] {
        let args = json!({"repo": "m/grule"});
        let all = answer(&a, &Principal::user(who), "lf_deps_build_facts", &args);
        let row = all["ok"].to_string().contains("maven:org.gx:listed");
        assert_eq!(row, there, "{who}: {all}");
    }
}

/// The declared part of a locked dependency is there for who sees the
/// platform that gives it, and for nobody else.
#[test]
fn a_declared_part_is_there_for_who_sees_the_platform() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("bob", BOB)]);
    for (who, there) in [("alice", true), ("bob", false)] {
        let args = json!({"repo": "m/glock", "coordinate": "maven:org.gy:locked"});
        let all = answer(&a, &Principal::user(who), "lf_deps_build_facts", &args);
        let row = &all["ok"]["results"]["results"][0];
        assert_eq!(row["build"]["value"], json!("3.3.70"), "{who}: {all}");
        assert_eq!(row["declared"].is_object(), there, "{who}: {all}");
    }
}

/// How a hop links to the one before does not change with another publisher
/// that the caller does not see.
#[test]
fn a_link_is_the_same_word_with_a_hidden_publisher() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("bob", BOB)]);
    for (who, ambiguous) in [("alice", true), ("bob", false)] {
        let args = json!({"repo": "m/ln-lib"});
        let all = answer(&a, &Principal::user(who), "lf_deps_impact", &args);
        let rows = all["ok"]["results"]["results"].as_array().unwrap();
        for (user, link) in [
            ("m/ln-user1", "same_module"),
            ("m/ln-user2", "internal"),
            ("m/ln-user3", "unlinked"),
        ] {
            let row = rows.iter().find(|r| r["repo"] == json!(user));
            let row = row.unwrap_or_else(|| panic!("{who}: no {user} in {all}"));
            assert_eq!(row["path"][1]["link"], json!(link), "{who} {user}: {row}");
            assert_eq!(row["via_ambiguous"], json!(ambiguous), "{who}: {row}");
        }
    }
}

/// A dependency by the git URL of a repository that the caller does not see
/// is not counted for who publishes the same name: in the number and in the
/// text.
#[test]
fn a_git_url_of_a_hidden_repo_is_not_a_dependent() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("bob", BOB)]);
    for (who, count) in [("alice", 2), ("bob", 1)] {
        let args = json!({"repo": "m/gl-pub"});
        let all = answer(&a, &Principal::user(who), "lf_deps_publishes", &args);
        let rows = all["ok"]["results"]["results"].as_array().unwrap();
        assert_eq!(rows.len(), 2, "{who}: {all}");
        for r in rows {
            assert_eq!(r["dependent_repos"], json!(count), "{who}: {all}");
        }
        let text = all["text"].as_str().unwrap();
        let said = text.matches(&format!(") dependents {count}")).count();
        assert_eq!(said, 2, "{who}: {text}");
    }
}

/// What only another branch publishes is no module of this one, whoever asks.
#[test]
fn a_repo_that_names_itself_has_no_module_of_another_branch() {
    let f = fixture();
    let a = restricted_core(f.full(), &[("alice", &["m/*"]), ("carol", CAROL)]);
    for who in ["alice", "carol"] {
        let args = json!({"repo": "m/self", "include_internal": true});
        let all = answer(&a, &Principal::user(who), "lf_deps_dependencies", &args);
        let body = all["ok"]["results"].to_string();
        for c in ["cargo:sf", "npm:sn"] {
            assert!(body.contains(c), "{who} {c}: {all}");
        }
        assert!(!body.contains("internal-resolved"), "{who}: {all}");
        assert!(!body.contains("4.4.47"), "{who}: {all}");
    }
}
