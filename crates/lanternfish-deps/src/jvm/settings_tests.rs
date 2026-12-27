//! What is read of settings, form by form, as Gradle 7.6, 8.14 and 9.2 have it.
//!
//! The first two tests have each form of [`super::gradle_unroll`] that has a
//! value, the others what is not on its list: there the name of the project is
//! open (it is left out, or has a `?`), and never another one.

use super::gradle_layout::tests::{all, differ};

fn check(kotlin: bool, before: &str, after: &str, cases: &[(&str, &str)]) {
    let mut bad = Vec::new();
    for (case, want) in cases {
        let settings = format!("{before}{case}{after}");
        differ(&mut bad, &settings, all(&settings, kotlin), want);
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Like [`check`], where each case leaves the same open.
fn check_open(kotlin: bool, before: &str, after: &str, want: &str, cases: &[&str]) {
    let cases: Vec<(&str, &str)> = cases.iter().map(|case| (*case, want)).collect();
    check(kotlin, before, after, &cases);
}

const VALUE_GROOVY: &str = "def s = 'lib-core'\ndef l = ['b', 'a', 'b']\ndef m = [k: 'v', w: 'x']\ndef d = new File(rootDir, 'x/y')\ninclude 'q'\ndef p = project(':q')\ninclude 'z-' + (";
const VALUE_KOTLIN: &str = "val s = \"lib-core\"\nval l = listOf(\"b\", \"a\", \"b\")\nval m = mapOf(\"k\" to \"v\", \"w\" to \"x\")\nval d = File(rootDir, \"x/y\")\ninclude(\"q\")\nval p = project(\":q\")\ninclude(\"z-\" + (";

/// What a value of the list is.
#[test]
fn each_value_that_is_read_in_groovy_is_that_of_gradle() {
    check(
        false,
        VALUE_GROOVY,
        ")",
        &[
            ("s", ":q@q :z-lib-core@z-lib-core"),
            ("\"$s\"", ":q@q :z-lib-core@z-lib-core"),
            ("\"${s}x\"", ":q@q :z-lib-corex@z-lib-corex"),
            ("s + 'x'", ":q@q :z-lib-corex@z-lib-corex"),
            ("'x' + s", ":q@q :z-xlib-core@z-xlib-core"),
            ("s - 'lib-'", ":q@q :z-core@z-core"),
            ("s - 'x'", ":q@q :z-lib-core@z-lib-core"),
            ("s.toLowerCase()", ":q@q :z-lib-core@z-lib-core"),
            ("s.toUpperCase()", ":q@q :z-LIB-CORE@z-LIB-CORE"),
            ("s.capitalize()", ":q@q :z-Lib-core@z-Lib-core"),
            ("' x '.trim()", ":q@q :z-x@z-x"),
            ("s.startsWith('lib')", ":q@q :z-true@z-true"),
            ("s.endsWith('lib')", ":q@q :z-false@z-false"),
            ("s.contains('-')", ":q@q :z-true@z-true"),
            ("s.equals('lib-core')", ":q@q :z-true@z-true"),
            ("s.isEmpty()", ":q@q :z-false@z-false"),
            ("''.isBlank()", ":q@q :z-true@z-true"),
            ("s.length()", ":q@q :z-8@z-8"),
            ("s.size()", ":q@q :z-8@z-8"),
            ("s.replace('lib', 'x')", ":q@q :z-x-core@z-x-core"),
            ("s.indexOf('b')", ":q@q :z-2@z-2"),
            ("s.lastIndexOf('x')", ":q@q :z--1@z--1"),
            ("s.substring(4)", ":q@q :z-core@z-core"),
            ("s.substring(0, 3)", ":q@q :z-lib@z-lib"),
            ("s.split('-')[1]", ":q@q :z-core@z-core"),
            ("s.tokenize('-')[0]", ":q@q :z-lib@z-lib"),
            ("'a b'.tokenize()[1]", ":q@q :z-b@z-b"),
            ("s.minus('lib-')", ":q@q :z-core@z-core"),
            ("s == 'lib-core'", ":q@q :z-true@z-true"),
            ("s != 'x'", ":q@q :z-true@z-true"),
            ("!s", ":q@q :z-false@z-false"),
            ("s ? 'y' : 'n'", ":q@q :z-y@z-y"),
            ("s ?: 'n'", ":q@q :z-lib-core@z-lib-core"),
            ("null ?: 'n'", ":q@q :z-n@z-n"),
            ("s && true", ":q@q :z-true@z-true"),
            ("s in l", ":q@q :z-false@z-false"),
            ("'a' in l", ":q@q :z-true@z-true"),
            ("'a' !in l", ":q@q :z-false@z-false"),
            ("l[0]", ":q@q :z-b@z-b"),
            ("l.first()", ":q@q :z-b@z-b"),
            ("l.last()", ":q@q :z-b@z-b"),
            ("l.size()", ":q@q :z-3@z-3"),
            ("l.join('-')", ":q@q :z-b-a-b@z-b-a-b"),
            ("l.join()", ":q@q :z-bab@z-bab"),
            ("l.contains('a')", ":q@q :z-true@z-true"),
            ("l.isEmpty()", ":q@q :z-false@z-false"),
            ("l.sort().join('')", ":q@q :z-abb@z-abb"),
            ("l.toSorted().join('')", ":q@q :z-abb@z-abb"),
            ("l.unique().join('')", ":q@q :z-ba@z-ba"),
            ("l.toSet().size()", ":q@q :z-2@z-2"),
            ("l.reverse().join('')", ":q@q :z-bab@z-bab"),
            ("l.get(1)", ":q@q :z-a@z-a"),
            ("l.collect { it + 'x' }.join('')", ":q@q :z-bxaxbx@z-bxaxbx"),
            ("l.findAll { it != 'b' }.join('')", ":q@q :z-a@z-a"),
            ("l.find { it != 'b' }", ":q@q :z-a@z-a"),
            ("l.any { it == 'a' }", ":q@q :z-true@z-true"),
            ("l.every { it }", ":q@q :z-true@z-true"),
            ("l*.toUpperCase().join('')", ":q@q :z-BAB@z-BAB"),
            ("(l + 'c').join('')", ":q@q :z-babc@z-babc"),
            ("(l + ['c']).join('')", ":q@q :z-babc@z-babc"),
            ("(l - 'b').join('')", ":q@q :z-a@z-a"),
            ("l.plus('c').join('')", ":q@q :z-babc@z-babc"),
            ("l.minus('b').join('')", ":q@q :z-a@z-a"),
            ("m.k", ":q@q :z-v@z-v"),
            ("m['w']", ":q@q :z-x@z-x"),
            ("m.get('k')", ":q@q :z-v@z-v"),
            ("m.nope ?: 'n'", ":q@q :z-n@z-n"),
            ("m.containsKey('k')", ":q@q :z-true@z-true"),
            ("m.size()", ":q@q :z-2@z-2"),
            ("m.keySet().join('')", ":q@q :z-kw@z-kw"),
            ("m.values().join('')", ":q@q :z-vx@z-vx"),
            ("m.isEmpty()", ":q@q :z-false@z-false"),
            (
                "m.collect { k, v -> k + v }.join('')",
                ":q@q :z-kvwx@z-kvwx",
            ),
            ("m.findAll { it.key == 'k' }.size()", ":q@q :z-1@z-1"),
            ("d.name", ":q@q :z-y@z-y"),
            ("d.parentFile.name", ":q@q :z-x@z-x"),
            ("new File(d, '../w').canonicalFile.name", ":q@q :z-w@z-w"),
            ("p.name", ":q@q :z-q@z-q"),
            ("p.path.replace(':', '')", ":q@q :z-q@z-q"),
            ("p.projectDir.name", ":q@q :z-q@z-q"),
            ("p.parent == rootProject", ":q@q :z-true@z-true"),
            ("p == project(':q')", ":q@q :z-true@z-true"),
            ("(s as String)", ":q@q :z-lib-core@z-lib-core"),
            ("['a', 'b'] as Set == null", ":q@q :z-false@z-false"),
            ("{ -> 'c' }()", ":q@q :z-c@z-c"),
            ("({ it + 'c' })('k')", ":q@q :z-kc@z-kc"),
            ("true ? 'a' : 'b'", ":q@q :z-a@z-a"),
            ("(s == 'x' || s == 'lib-core')", ":q@q :z-true@z-true"),
            ("1 == 1", ":q@q :z-true@z-true"),
        ],
    );
}

/// The same in Kotlin.
#[test]
fn each_value_that_is_read_in_kotlin_is_that_of_gradle() {
    check(
        true,
        VALUE_KOTLIN,
        "))",
        &[
            ("s", ":q@q :z-lib-core@z-lib-core"),
            ("\"$s.x\"", ":q@q :z-lib-core.x@z-lib-core.x"),
            ("\"${s}x\"", ":q@q :z-lib-corex@z-lib-corex"),
            ("s + \"x\"", ":q@q :z-lib-corex@z-lib-corex"),
            ("s.lowercase()", ":q@q :z-lib-core@z-lib-core"),
            ("s.uppercase()", ":q@q :z-LIB-CORE@z-LIB-CORE"),
            ("\" x \".trim()", ":q@q :z-x@z-x"),
            ("s.startsWith(\"lib\")", ":q@q :z-true@z-true"),
            ("s.endsWith(\"lib\")", ":q@q :z-false@z-false"),
            ("s.contains(\"-\")", ":q@q :z-true@z-true"),
            ("s.isEmpty()", ":q@q :z-false@z-false"),
            ("s.isNotEmpty()", ":q@q :z-true@z-true"),
            ("s.isBlank()", ":q@q :z-false@z-false"),
            ("s.isNotBlank()", ":q@q :z-true@z-true"),
            ("s.length", ":q@q :z-8@z-8"),
            ("s.replace(\"lib\", \"x\")", ":q@q :z-x-core@z-x-core"),
            ("s.indexOf(\"b\")", ":q@q :z-2@z-2"),
            ("s.substring(4)", ":q@q :z-core@z-core"),
            ("s.substring(0, 3)", ":q@q :z-lib@z-lib"),
            ("s.removePrefix(\"lib-\")", ":q@q :z-core@z-core"),
            ("s.removePrefix(\"x\")", ":q@q :z-lib-core@z-lib-core"),
            ("s.removeSuffix(\"core\")", ":q@q :z-lib-@z-lib-"),
            ("s.removeSuffix(\"x\")", ":q@q :z-lib-core@z-lib-core"),
            ("\"-a-\".removeSurrounding(\"-\")", ":q@q :z-a@z-a"),
            ("\"-\".removeSurrounding(\"-\")", ":q@q :z--@z--"),
            ("\"-a\".removeSurrounding(\"-\")", ":q@q :z--a@z--a"),
            ("s.substringAfter(\"-\")", ":q@q :z-core@z-core"),
            ("s.substringAfter(\"x\")", ":q@q :z-lib-core@z-lib-core"),
            ("s.substringBefore(\"-\")", ":q@q :z-lib@z-lib"),
            ("s.substringBefore(\"x\")", ":q@q :z-lib-core@z-lib-core"),
            ("\"a-b-c\".substringAfterLast(\"-\")", ":q@q :z-c@z-c"),
            ("\"a-b-c\".substringBeforeLast(\"-\")", ":q@q :z-a-b@z-a-b"),
            ("s.split(\"-\")[1]", ":q@q :z-core@z-core"),
            ("\"a--\".split(\"-\").size", ":q@q :z-3@z-3"),
            ("s == \"lib-core\"", ":q@q :z-true@z-true"),
            ("s != \"x\"", ":q@q :z-true@z-true"),
            ("\"a\" in l", ":q@q :z-true@z-true"),
            ("\"a\" !in l", ":q@q :z-false@z-false"),
            ("l[0]", ":q@q :z-b@z-b"),
            ("l.first()", ":q@q :z-b@z-b"),
            ("l.last()", ":q@q :z-b@z-b"),
            ("l.size", ":q@q :z-3@z-3"),
            ("l.joinToString(\"-\")", ":q@q :z-b-a-b@z-b-a-b"),
            ("l.joinToString(\"\")", ":q@q :z-bab@z-bab"),
            ("l.contains(\"a\")", ":q@q :z-true@z-true"),
            ("l.isEmpty()", ":q@q :z-false@z-false"),
            ("l.isNotEmpty()", ":q@q :z-true@z-true"),
            ("l.sorted().joinToString(\"\")", ":q@q :z-abb@z-abb"),
            ("l.distinct().joinToString(\"\")", ":q@q :z-ba@z-ba"),
            ("l.toSet().size", ":q@q :z-2@z-2"),
            ("l.reversed().joinToString(\"\")", ":q@q :z-bab@z-bab"),
            (
                "l.map { it + \"x\" }.joinToString(\"\")",
                ":q@q :z-bxaxbx@z-bxaxbx",
            ),
            (
                "l.filter { it != \"b\" }.joinToString(\"\")",
                ":q@q :z-a@z-a",
            ),
            (
                "l.filterNot { it == \"b\" }.joinToString(\"\")",
                ":q@q :z-a@z-a",
            ),
            ("l.first { it != \"b\" }", ":q@q :z-a@z-a"),
            ("l.firstOrNull { it == \"c\" } ?: \"n\"", ":q@q :z-n@z-n"),
            ("l.find { it != \"b\" }", ":q@q :z-a@z-a"),
            ("l.any { it == \"a\" }", ":q@q :z-true@z-true"),
            ("l.none { it == \"a\" }", ":q@q :z-false@z-false"),
            ("l.all { it != \"\" }", ":q@q :z-true@z-true"),
            ("(l + \"c\").joinToString(\"\")", ":q@q :z-babc@z-babc"),
            (
                "(l + listOf(\"c\")).joinToString(\"\")",
                ":q@q :z-babc@z-babc",
            ),
            ("(l - \"a\").joinToString(\"\")", ":q@q :z-bb@z-bb"),
            ("m[\"w\"]", ":q@q :z-x@z-x"),
            ("m.getValue(\"k\")", ":q@q :z-v@z-v"),
            ("m.containsKey(\"k\")", ":q@q :z-true@z-true"),
            ("m.size", ":q@q :z-2@z-2"),
            ("m.keys.joinToString(\"\")", ":q@q :z-kw@z-kw"),
            ("m.values.joinToString(\"\")", ":q@q :z-vx@z-vx"),
            ("d.name", ":q@q :z-y@z-y"),
            ("d.parentFile.name", ":q@q :z-x@z-x"),
            ("d.resolve(\"w\").name", ":q@q :z-w@z-w"),
            ("p.name", ":q@q :z-q@z-q"),
            ("p.path.replace(\":\", \"\")", ":q@q :z-q@z-q"),
            ("p.projectDir.name", ":q@q :z-q@z-q"),
            ("if (s == \"x\") \"a\" else \"b\"", ":q@q :z-b@z-b"),
            ("(s as String)", ":q@q :z-lib-core@z-lib-core"),
            ("s.let { it + \"x\" }", ":q@q :z-lib-corex@z-lib-corex"),
            ("s.run { \"x\" }", ":q@q :z-x@z-x"),
            ("s.also { }", ":q@q :z-lib-core@z-lib-core"),
            ("run { \"r\" }", ":q@q :z-r@z-r"),
            (
                "listOf(\"a\" to \"b\").map { it.first + it.second }.joinToString(\"\")",
                ":q@q :z-ab@z-ab",
            ),
            ("setOf(\"a\", \"a\").size", ":q@q :z-1@z-1"),
        ],
    );
}

/// A call, an operator or a number that is not on the list.
#[test]
fn a_value_that_is_not_read_in_groovy_is_not_known() {
    check_open(
        false,
        VALUE_GROOVY,
        ")",
        ":q@q",
        &[
            "s.reverse()",
            "s.center(12, 'x')",
            "s[0..2]",
            "s[0]",
            "s * 2",
            "s.next()",
            "s.padLeft(12, 'x')",
            "s.take(3)",
            "s.drop(4)",
            "s.replaceAll('l', 'x')",
            "s.replaceFirst('b', 'x')",
            "s.replace('b' as char, 'x' as char)",
            "s.uncapitalize()",
            "s.concat('x')",
            "s.substring(-1 + 1)",
            "s.split('b.')[0]",
            "s.find('c.*')",
            "s =~ 'x'",
            "s ==~ 'lib.*'",
            "s.hashCode()",
            "s.toList().join('')",
            "s.dropRight(2)",
            "s.takeRight(2)",
            "s.expand()",
            "s.count('b')",
            "s.matches('lib.*')",
            "s.eachMatch('b') { }",
            "\"${-> s}\"",
            "String.valueOf(s)",
            "String.format('%s', s)",
            "new StringBuilder(s).reverse()",
            "l.max()",
            "l.min()",
            "l.sum()",
            "l.inject('') { a, b -> a + b }",
            "l.collectEntries { [it, it] }.size()",
            "l.collectMany { [it, it] }.join('')",
            "l.groupBy { it }.size()",
            "l.withIndex().size()",
            "l.indexed().size()",
            "l.head()",
            "l.tail().join('')",
            "l.init().join('')",
            "l.take(1).join('')",
            "l.drop(1).join('')",
            "l.subList(0, 1).join('')",
            "l.indexOf('a')",
            "l.count('b')",
            "l.collate(2).size()",
            "l.intersect(['a']).join('')",
            "l.disjoint(['c'])",
            "l[0..1].join('')",
            "l[0, 1].join('')",
            "l.sort { a, b -> b <=> a }.join('')",
            "l.sort { it }.join('')",
            "l.unique { it }.join('')",
            "l.grep { it == 'a' }.join('')",
            "l.split { it == 'a' }.size()",
            "l.combinations().size()",
            "l.pop()",
            "l.removeAt(0)",
            "l.remove(0)",
            "m.collectEntries { k, v -> [v, k] }.size()",
            "m.max { it.value }.key",
            "m.sort().size()",
            "m.remove('k')",
            "m.getOrDefault('n', 'y')",
            "d.path.length()",
            "d.canonicalPath.hashCode()",
            "d.toURI().scheme",
            "d.exists()",
            "p.buildFileName",
            "p.toString()",
            "p.properties.size()",
            "p.class.simpleName",
            "010",
            "0x1f",
            "1_0",
            "3 % 2",
            "~1",
            "-1",
            "1 << 2",
            "1.5",
            "2 > 1",
            "s > 'a'",
            "s instanceof String",
            "s.class.simpleName",
            "System.getProperty('no')",
            "System.getenv('NO_X')",
            "gradle.gradleVersion",
            "new Date(0).time",
            "{ it -> it }.call('a').reverse()",
            "s?.reverse()",
            "s.tr('a-y', 'b-z')",
            "s.bytes.length",
            "s.chars().count()",
            "s.codePointAt(0)",
            "s.compareTo('a')",
            "s.equalsIgnoreCase('LIB-CORE')",
            "s.isNumber()",
            "s.intern().reverse()",
            "s.stripIndent().reverse()",
            "s.readLines().size()",
            "s.denormalize().reverse()",
            "l[-1]",
            "l.sort(false).join('')",
            "(1..3).join('')",
            "p.children.isEmpty()",
        ],
    );
    check(
        false,
        VALUE_GROOVY,
        ")",
        &[
            ("s.with { it + 'x' }", ":q@q :z-lib-corex@z-lib-corex"),
            ("s <=> 'b'", "?@?"),
            ("m.find { it.key == 'w' }.value", ":q@q :z-x@z-x"),
            ("m.any { it.key == 'w' }", ":q@q :z-true@z-true"),
            ("1 + 2", ":q@q :z-3@z-3"),
            ("7.intdiv(2)", "?@?"),
            ("2 ** 3", "?@?"),
            ("5 & 3", "?@?"),
            ("5 ^ 3", "?@?"),
        ],
    );
}

/// The same in Kotlin.
#[test]
fn a_value_that_is_not_read_in_kotlin_is_not_known() {
    check_open(
        true,
        VALUE_KOTLIN,
        "))",
        ":q@q",
        &[
            "s.reversed()",
            "s.take(3)",
            "s.takeLast(3)",
            "s.drop(4)",
            "s.dropLast(2)",
            "s.first()",
            "s.last()",
            "s[0]",
            "s.substring(0..2)",
            "s.replaceFirst(\"b\", \"x\")",
            "s.replaceFirstChar { it.uppercase() }",
            "s.replace(Regex(\"[a-c]\"), \"x\")",
            "s.replaceBefore(\"-\", \"x\")",
            "s.replaceAfter(\"-\", \"x\")",
            "s.replaceRange(0, 1, \"x\")",
            "s.removeRange(0, 4)",
            "s.removeSurrounding(\"l\", \"e\")",
            "s.trimStart('l')",
            "s.trimEnd('e')",
            "s.trim('l')",
            "s.padStart(12, 'x')",
            "s.padEnd(12, 'x')",
            "s.repeat(2)",
            "s.filter { it != 'b' }",
            "s.map { it }.joinToString(\"\")",
            "s.format()",
            "s.plus(\"x\")",
            "s.ifEmpty { \"x\" }",
            "s.takeIf { false } ?: \"n\"",
            "s.orEmpty().reversed()",
            "s.lines().size",
            "s.chunked(2).size",
            "s.toList().size",
            "s.count { it == 'b' }",
            "s.split(\"-\", limit = 1).size",
            "s.split(Regex(\"b\")).size",
            "s.contentEquals(\"x\")",
            "s.compareTo(\"a\")",
            "s.equals(\"LIB-CORE\", ignoreCase = true)",
            "s.startsWith(\"LIB\", true)",
            "s.contains(\"LIB\", ignoreCase = true)",
            "s.hashCode()",
            "s.toCharArray().size",
            "s.commonPrefixWith(\"lix\")",
            "s.matches(Regex(\"lib.*\"))",
            "l.max()",
            "l.minOf { it }",
            "l.sortedDescending().joinToString(\"\")",
            "l.sortedBy { it.length }.joinToString(\"\")",
            "l.drop(1).joinToString(\"\")",
            "l.take(1).joinToString(\"\")",
            "l.dropLast(1).joinToString(\"\")",
            "l.subList(0, 1).joinToString(\"\")",
            "l.indexOf(\"a\")",
            "l.count { it == \"b\" }",
            "l.fold(\"\") { a, b -> a + b }",
            "l.reduce { a, b -> a + b }",
            "l.associateWith { it }.size",
            "l.groupBy { it }.size",
            "l.zip(l).size",
            "l.flatMap { listOf(it, it) }.size",
            "l.mapIndexed { i, x -> \"$i$x\" }.joinToString(\"\")",
            "l.mapNotNull { it }.joinToString(\"\")",
            "l.partition { it == \"a\" }.first.size",
            "l.chunked(2).size",
            "l.windowed(2).size",
            "l.joinToString(\"-\") { it + \"x\" }",
            "l.joinToString(separator = \"+\")",
            "l.joinToString(\"\", \"x\", \"y\")",
            "l.getOrNull(5) ?: \"n\"",
            "l.elementAt(1)",
            "l.slice(0..1).size",
            "l.single { it == \"a\" }.reversed()",
            "l.withIndex().count()",
            "l.lastIndex",
            "m.filterKeys { it == \"k\" }.size",
            "m.mapValues { it.value + \"x\" }.size",
            "m.getOrDefault(\"n\", \"y\")",
            "m.toList().size",
            "m.entries.first().key.reversed()",
            "m.maxByOrNull { it.value }!!.key",
            "d.nameWithoutExtension",
            "d.extension",
            "d.exists()",
            "d.toURI().scheme",
            "d.path.length",
            "p.buildFileName",
            "p.toString()",
            "7 / 2",
            "7 % 2",
            "1 shl 2",
            "5 and 3",
            "2 > 1",
            "1.5",
            "-1",
            "0x1f",
            "1_0",
            "\"%s-x\".format(s)",
            "StringBuilder(s).reverse()",
            "when (s) { \"x\" -> \"a\"; else -> \"b\" }",
            "s is String",
            "System.getenv(\"NO_X\")",
            "System.getProperty(\"no\")",
            "gradle.gradleVersion",
            "listOf(1, 2).sum()",
            "try { \"a\" } finally { }",
            "lazy { \"a\" }.value",
            "s::class.simpleName",
            "s.javaClass.simpleName",
            "java.io.File(\"a\").name.reversed()",
            "s.apply { }.reversed()",
            "s.toRegex().pattern",
            "emptyList<String>().size",
            "(1..3).joinToString(\"\")",
        ],
    );
    check(
        true,
        VALUE_KOTLIN,
        "))",
        &[
            (
                "m.map { it.key + it.value }.joinToString(\"\")",
                ":q@q :z-kvwx@z-kvwx",
            ),
            ("1 + 2", ":q@q :z-3@z-3"),
            ("buildString { append(\"x\") }", "?@?"),
            ("maxOf(\"a\", \"b\")", "?@?"),
            ("minOf(\"a\", \"b\")", "?@?"),
            ("arrayOf(\"a\").size", ":q@q :z-1@z-1"),
            ("sequenceOf(\"a\").count()", ":q@q :z-1@z-1"),
        ],
    );
}

/// What a statement leaves of the names, the folders and the projects.
#[test]
fn a_statement_in_groovy_changes_what_it_can() {
    check(
        false,
        "include 'one', 'two'\ndef names = ['one', 'k']\ndef map = [mone: 'maps/one']\ndef base = 'bs'\n",
        "\nnames.each { include \"n-$it\" }\nmap.each { k, d -> include k; project(\":$k\").projectDir = file(d) }\ninclude \"b-$base\"",
        &[
            (
                "rootProject.children.toList().first().name = 'zz'",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(':two').\"name\" = 'zz'",
                ":one@one :zz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(':two')['name'] = 'zz'",
                ":one@one :zz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(':two').metaClass.setProperty(project(':two'), 'projectDir', file('zz'))",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "settings.invokeMethod('include', ['zz'] as String[])",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "\"include\"('zz')",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "settings.\"include\"('zz')",
                ":one@one :two@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "this.with { include 'zz' }",
                ":one@one :two@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "settings.with { include 'zz' }",
                ":one@one :two@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "Eval.me('s', settings, \"s.include('zz')\")",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "['zz'].each(settings.&include)",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "[':two'].each { settings.&project.call(it).name = 'zz' }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "switch (1) { case 1: project(':two').name = 'zz' }",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "switch ('two') { case ~/t.*/: project(':two').name = 'zz'; break; default: project(':two').name = 'yy' }",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "do { project(':two').name = 'zz' } while (false)",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "try { throw new Exception() } catch (e) { project(':two').name = 'zz' } finally { base = 'fin' }",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "synchronized (this) { project(':two').name = 'zz' }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "({ project(':two').name = 'zz' })()",
                ":one@one :zz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "(1..2).each { include \"r$it\" }",
                ":one@one :two@two :r1@r1 :r2@r2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "1.upto(2) { include \"r$it\" }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "3.step(9, 3) { include \"r$it\" }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(':two').tap { name = 'zz' }",
                ":one@one :zz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "def (qa, qb) = ['ka', 'kb']; include qa; project(':two').name = qb",
                ":one@one :kb@two :ka@ka :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "class Foo { static void go(s) { s.include 'zz'; s.project(':two').name = 'fo' } }; Foo.go(settings)",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "class Bar { def s; def go() { s.project(':two').name = 'ba' } }; new Bar(s: settings).go()",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.removeAll { it == 'one' }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.retainAll { it == 'one' }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.clear()",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names -= 'one'",
                ":one@one :two@two :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names[0] = 'nx'",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.set(0, 'nx')",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.putAt(0, 'nx')",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.remove(0)",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            ("names.pop()", ":one@one :two@two :mone@maps/one :b-bs@b-bs"),
            (
                "names.push('nx')",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.add(0, 'nx')",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.with { add('nx') }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "Collections.reverse(names)",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.replaceAll { it + 'x' }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.sort { a, b -> b <=> a }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.leftShift('nx')",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names += ['nx', 'ny']",
                ":one@one :two@two :n-one@n-one :n-k@n-k :n-nx@n-nx :n-ny@n-ny :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names = names.reverse()",
                ":one@one :two@two :n-k@n-k :n-one@n-one :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names = names*.plus('x')",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names = names.collectMany { [it, it + '2'] }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names = names.inject([]) { a, b -> a + (b + 'i') }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names = (names as Set).toList().take(1)",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names = names.withIndex().collect { n, i -> \"$n$i\" }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "map.remove('mone')",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map.mone = 'chg'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@chg :b-bs@b-bs",
            ),
            (
                "map['mtwo'] = 'chg'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :mtwo@chg :b-bs@b-bs",
            ),
            (
                "map.put('mthree', 'm3')",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :mthree@m3 :b-bs@b-bs",
            ),
            (
                "map << [mfour: 'm4']",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map.each { it.value = it.value + 'x' }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map.entrySet().removeIf { it.key == 'mone' }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map = map.collectEntries { k, d -> [k + 'x', d] }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map.replaceAll { k, d -> d + 'r' }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "base = base.reverse()",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base += 'x'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bsx@b-bsx",
            ),
            (
                "base *= 2",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base -= 'b'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-s@b-s",
            ),
            ("base++", "?@? ?@? :mone@maps/one"),
            (
                "base = base ? 'q' : 'r'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-q@b-q",
            ),
            (
                "base ?= 'q'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "if (base == 'bs') base = 'if'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-if@b-if",
            ),
            (
                "if (base =~ /b/) { base = 'rx' }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "if (base in ['bs']) base = 'in'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-in@b-in",
            ),
            (
                "while (base.length() < 5) base += 'w'",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "for (;;) { base = 'fr'; break }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = { 'cl' }()",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-cl@b-cl",
            ),
            (
                "base = [base, 'q'].max()",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = new StringBuilder(base).append('sb').toString()",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = \"$base\".concat('gs').toString()",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "def base2 = base; base2 += 'q'; include base2",
                ":one@one :two@two :bsq@bsq :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "ext.two = 'x'; project(':two').name = ext.two",
                ":one@one :x@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.each { it.name = it.name.reverse() }",
                "?@one ?@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.eachWithIndex { p, i -> p.name = \"i$i\" }",
                ":i0@one :i1@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.any { it.name = 'any' }",
                ":any@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.find { it.name == 'two' }.name = 'fnd'",
                ":one@one :fnd@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.findAll { it.name =~ 'o' }*.setBuildFileName('odd.gradle')",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.collect { it }.each { it.projectDir = file(\"cl/$it.name\") }",
                ":one@cl/one :two@cl/two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.each { p -> p.projectDir = new File(p.projectDir.parentFile, 'pf/' + p.name) }",
                ":one@pf/one :two@pf/two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.each { it.projectDir = it.projectDir.toPath().resolve('tp').toFile() }",
                ":one@one/tp :two@two/tp :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.each { if (it.name == 'two') return; it.name = 'n' + it.name }",
                ":none@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.grep { it.name == 'two' }.each { it.name = 'gr' }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.inject('') { a, p -> p.name = p.name + a; 'j' }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "for (p in rootProject.children) { if (p.name == 'one') continue; p.name = 'l' + p.name; break }",
                ":one@one :ltwo@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "def walk(p, String x = 'w') { p.children.each { it.name = x + it.name; walk(it, x) } }; walk(rootProject)",
                ":wone@one :wtwo@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "gradle.settingsEvaluated { it.project(':two').name = 'zz' }",
                ":one@one :zz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "gradle.settingsEvaluated { s -> s.rootProject.children.each { it.name = 'e' + it.name } }",
                ":eone@one :etwo@two :en-one@n-one :en-k@n-k :emone@maps/one :eb-bs@b-bs",
            ),
            (
                "gradle.projectsLoaded { it.rootProject.childProjects.each { k, p -> p.ext.zz = 1 } }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "gradle.beforeSettings { }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "def m = settings.class.getMethod('project', String); m.invoke(settings, ':two').name = 'rf'",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "println(base = 'pr')",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "def q = (base = 'as'); include q",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "[1, 2].each { base = \"e$it\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-e2@b-e2",
            ),
            (
                "base.each { include 'c' + it }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "base.eachMatch('b') { include 'em' }",
                ":one@one :two@two :em@em :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(*['s1', 's2'])",
                ":one@one :two@two :s1@s1 :s2@s2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(['s1', 's2'] as String[])",
                ":one@one :two@two :s1@s1 :s2@s2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include 'zz', *names",
                ":one@one :two@two :zz@zz :k@k :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            ("return", ":one@one :two@two"),
            ("if (base) return", ":one@one :two@two"),
            (
                "if (System.getenv('NO_X')) return",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "assert base",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "int n = 3; n <<= 1; include \"n$n\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "def s = \"a${-> base}\"; base = 'lz'; include s",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-lz@b-lz",
            ),
            (
                "def n2 = 010; include \"n$n2\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include \"x${1 + 2 * 3}\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include 'a' + 1 + 2",
                ":one@one :two@two :a12@a12 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include 'x'.plus(5 % 3)",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include (true ? 'tt' : 'ff')",
                ":one@one :two@two :tt@tt :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include base ?: 'none'",
                ":one@one :two@two :bs@bs :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include base?.trim()",
                ":one@one :two@two :bs@bs :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
        ],
    );
}

/// The same in Kotlin.
#[test]
fn a_statement_in_kotlin_changes_what_it_can() {
    check(
        true,
        "include(\"one\", \"two\")\nval names = mutableListOf(\"one\", \"k\")\nval map = mutableMapOf(\"mone\" to \"maps/one\")\nvar base = \"bs\"\n",
        "\nnames.forEach { include(\"n-$it\") }\nmap.forEach { (k, d) -> include(k); project(\":$k\").projectDir = file(d) }\ninclude(\"b-$base\")",
        &[
            (
                "rootProject.children.first().name = \"zz\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.toList()[0].name = \"zz\"",
                "?@one ?@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.elementAt(1).name = \"zz\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "with(settings) { include(\"zz\"); project(\":two\").name = \"wz\" }",
                ":one@one :wz@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "settings.apply { include(\"zz\"); project(\":two\").name = \"wz\" }",
                ":one@one :wz@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "settings.run { project(\":two\").name = \"wz\" }",
                ":one@one :wz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "run { project(\":two\").name = \"wz\" }",
                ":one@one :wz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "listOf(\"zz\").forEach(settings::include)",
                ":one@one :two@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "val ff: (String) -> Unit = { include(it) }; ff(\"zz\")",
                ":one@one :two@two :zz@zz :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "val gg = fun(n: String) { project(\":two\").name = n }; gg(\"zz\")",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "(fun() { project(\":two\").name = \"an\" })()",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "infix fun String.nm(o: String) { project(this).name = o }; \":two\" nm \"zz\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "operator fun String.unaryPlus() { include(this) }; +\"zz\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "object Ob { fun go(s: Settings) { s.include(\"zz\"); s.project(\":two\").name = \"ob\" } }; Ob.go(settings)",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "class Kl(val s: Settings) { fun go() { s.project(\":two\").name = \"kl\" } }; Kl(settings).go()",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "lbl@ for (x in 1..3) { for (y in 1..3) { if (y == 2) { project(\":two\").name = \"z$x$y\"; break@lbl } } }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "do { project(\":two\").name = \"zz\" } while (false)",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "try { error(\"x\") } catch (e: Exception) { project(\":two\").name = \"zz\" } finally { base = \"fin\" }",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "when { base == \"bs\" -> project(\":two\").name = \"zz\" }",
                "?@? ?@? ?@? ?@? ?@? ?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "when (base) { is String -> base = \"ws\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "when (base) { in listOf(\"bs\") -> base = \"wi\"; else -> base = \"we\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = when (base) { \"bs\" -> \"wv\"; else -> \"wx\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = if (base.length > 1) \"iv\" else \"ix\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = base.reversed()",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base += \"x\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bsx@b-bsx",
            ),
            (
                "base = base.let { it + \"l\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bsl@b-bsl",
            ),
            (
                "base = base.also { include(\"al\") }",
                ":one@one :two@two :al@al :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "base = buildString { append(base); append(\"q\") }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = base.takeIf { it == \"zz\" } ?: \"el\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "base = base.run { this + \"r\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bsr@b-bsr",
            ),
            (
                "while (base.length < 5) base += \"w\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "repeat(2) { base += \"$it\" }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one",
            ),
            (
                "for (i in 0 until 2) include(\"u$i\")",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "for (i in 2 downTo 1) { include(\"u$i\") }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "(1..2).forEach { include(\"r$it\") }",
                ":one@one :two@two :r1@r1 :r2@r2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.removeAt(0)",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.remove(\"one\")",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.removeIf { it == \"one\" }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.removeAll { it == \"one\" }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.clear()",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names[0] = \"nx\"",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.set(0, \"nx\")",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.add(0, \"nx\")",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.replaceAll { it + \"x\" }",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.sortDescending()",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.reverse()",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.apply { add(\"nx\") }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :n-nx@n-nx :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.also { it.add(\"nx\") }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :n-nx@n-nx :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names -= \"one\"",
                ":one@one :two@two :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names += listOf(\"nx\", \"ny\")",
                ":one@one :two@two :n-one@n-one :n-k@n-k :n-nx@n-nx :n-ny@n-ny :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.addAll(names.map { it + \"2\" })",
                ":one@one :two@two :n-one@n-one :n-k@n-k :n-one2@n-one2 :n-k2@n-k2 :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.retainAll(listOf(\"one\"))",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "names.shuffle(kotlin.random.Random(1))",
                ":one@one :two@two :mone@maps/one :b-bs@b-bs",
            ),
            (
                "map.remove(\"mone\")",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map[\"mtwo\"] = \"chg\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :mtwo@chg :b-bs@b-bs",
            ),
            (
                "map.put(\"mthree\", \"m3\")",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :mthree@m3 :b-bs@b-bs",
            ),
            (
                "map.replaceAll { _, d -> d + \"r\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map += \"mfour\" to \"m4\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map.getOrPut(\"mfive\") { \"m5\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "map.keys.removeIf { it == \"mone\" }",
                ":one@one :two@two :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "rootProject.children.forEach { it.name = it.name.reversed() }",
                "?@one ?@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.forEachIndexed { i, p -> p.name = \"i$i\" }",
                ":i0@one :i1@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.filter { it.name.startsWith(\"t\") }.forEach { it.name = \"st\" }",
                ":one@one :st@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.onEach { it.name = \"o\" + it.name }",
                ":oone@one :otwo@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.map { it }.last().name = \"ls\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.associateBy { it.name }[\"two\"]!!.name = \"as\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.partition { it.name == \"two\" }.first.forEach { it.name = \"pt\" }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.forEach { p -> p.projectDir = p.projectDir.resolveSibling(\"rs-\" + p.name) }",
                ":one@? :two@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.forEach { p -> p.projectDir = File(p.projectDir.parentFile, \"pf/\" + p.name) }",
                ":one@pf/one :two@pf/two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.forEach { p -> p.projectDir = p.projectDir.toPath().resolve(\"tp\").toFile() }",
                ":one@one/tp :two@two/tp :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.single { it.name == \"two\" }.apply { name = \"sg\" }",
                ":one@one :sg@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "rootProject.children.forEach { if (it.name == \"two\") return@forEach; it.name = \"n\" + it.name }",
                ":none@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "for (p in rootProject.children) { if (p.name == \"one\") continue; p.name = \"l\" + p.name; break }",
                ":one@one :ltwo@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "fun walk(p: ProjectDescriptor, x: String = \"w\") { p.children.forEach { it.name = x + it.name; walk(it, x) } }; walk(rootProject)",
                ":wone@one :wtwo@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "gradle.settingsEvaluated { project(\":two\").name = \"zz\" }",
                ":one@one :zz@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "gradle.settingsEvaluated { rootProject.children.forEach { it.name = \"e\" + it.name } }",
                ":eone@one :etwo@two :en-one@n-one :en-k@n-k :emone@maps/one :eb-bs@b-bs",
            ),
            (
                "include(\"s1\", \"s2\")",
                ":one@one :two@two :s1@s1 :s2@s2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(*arrayOf(\"s1\", \"s2\"))",
                ":one@one :two@two :s1@s1 :s2@s2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(*names.map { \"m$it\" }.toTypedArray())",
                ":one@one :two@two :mone@maps/one :mk@mk :n-one@n-one :n-k@n-k :b-bs@b-bs",
            ),
            (
                "include(listOf(\"s1\", \"s2\"))",
                ":one@one :two@two :s1@s1 :s2@s2 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(\"x${1 + 2 * 3}\")",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(\"a\" + 1 + 2)",
                ":one@one :two@two :a12@a12 :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(if (base == \"bs\") \"tt\" else \"ff\")",
                ":one@one :two@two :tt@tt :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "include(base.ifEmpty { \"none\" })",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "val (qa, qb) = listOf(\"ka\", \"kb\"); include(qa); project(\":two\").name = qb",
                ":one@one :kb@two :ka@ka :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "val lz by lazy { \"lz\" }; include(lz)",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "val gt: String get() = base + \"g\"; base = \"gt\"; include(gt)",
                ":one@one :two@two :gtg@gtg :n-one@n-one :n-k@n-k :mone@maps/one :b-gt@b-gt",
            ),
            (
                "if (base == \"bs\") { val base = \"inner\"; include(base) }",
                ":one@one :two@two :inner@inner :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(\":two\").run { name = \"rn\" }",
                ":one@one :rn@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(\":two\").let { p -> p.name = \"lt\" }",
                ":one@one :lt@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(\":two\").also { it.name = \"al\" }",
                ":one@one :al@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "project(\":two\").takeIf { true }?.name = \"ti\"",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "settings.javaClass.getMethod(\"project\", String::class.java).let { (it.invoke(settings, \":two\") as ProjectDescriptor).name = \"rf\" }",
                "?@? ?@? :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "extra[\"base\"] = \"ex\"",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "assert(base.isNotEmpty())",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
            (
                "require(base.isNotEmpty())",
                ":one@one :two@two :n-one@n-one :n-k@n-k :mone@maps/one :b-bs@b-bs",
            ),
        ],
    );
}

/// Variables, functions, closures and loops, and where they end.
#[test]
fn names_count_where_they_are_in_scope() {
    check(
        false,
        "",
        "",
        &[
            (
                "def base = 'x'\nif (true) { def inner = 'y'; include inner }\ninclude base",
                ":y@y :x@x",
            ),
            (
                "if (false) { def base = 'in' }\ninclude \"x-${rootProject.projectDir.name}\"",
                "",
            ),
            (
                "def base = 'x'\n[1].each { def other = 'y'; base = other }\ninclude base",
                ":y@y",
            ),
            (
                "def base = 'x'\ndef f() { def base = 'y'; return base }\ninclude f(), base",
                ":y@y :x@x",
            ),
            (
                "ext.base = 'x'\nif (true) { def base = 'y'; include base }\ninclude base",
                ":y@y :x@x",
            ),
            (
                "ext.base = 'x'\n[1].each { def base = 'y' }\ninclude base",
                ":x@x",
            ),
            (
                "ext.base = 'x'\ndef f(base) { include base }\nf('y')\ninclude base",
                ":y@y :x@x",
            ),
            (
                "ext.base = 'x'\ndef c = { String base -> include base }\nc('y')\ninclude base",
                ":y@y :x@x",
            ),
            (
                "for (base in ['y']) { include base }\next.base = 'x'\ninclude base",
                ":y@y :x@x",
            ),
            (
                "include 'a'\ndef f(p) { p.with { name = 'z'; projectDir = file('w') } }\nf(project(':a'))",
                ":z@w",
            ),
            (
                "def mod(String n, String d) { include n; project(\":$n\").with { name = \"q-$n\"; projectDir = file(d) } }\nmod('a', 'w/a')",
                ":q-a@w/a",
            ),
            (
                "include 'a'\nproject(':a').with { name = 'z'; projectDir = file('w') }",
                ":z@w",
            ),
            (
                "include 'a'\nproject(':a').with { projectDir = file('w'); name = 'z' }",
                ":z@w",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { it.with { projectDir = file(\"w/$name\") } }",
                ":a@w/a :b@w/b",
            ),
            (
                "include 'a'\nproject(':a').with { p -> p.name = 'z'; projectDir = file('w') }",
                ":z@w",
            ),
            (
                "include 'a'\nproject(':a').with { def name = 'z'; projectDir = file(\"w/$name\") }",
                ":a@w/z",
            ),
            ("include 'a'\nproject(':a').name += '-z'", ":a-z@a"),
            (
                "include 'a', 'b'\nrootProject.children.each { it.name += '-z' }",
                ":a-z@a :b-z@b",
            ),
            ("include 'a\\u002db'", ":a-b@a-b"),
            (
                "include 'a\\u002db', \"c\\55d\", 'e\\tf'.trim().replace('\\t', '')",
                ":a-b@a-b :c-d@c-d :ef@ef",
            ),
            (
                "include 'a'\nproject(':a').name = 'z'\nif (System.getenv('NO_X') == null) { include 'a' }",
                ":z@a :a@a",
            ),
            (
                "include 'a'\nproject(':a').projectDir = file('w')\nif (System.getenv('NO_X') == null) { include 'a' }",
                ":a@w",
            ),
            (
                "include 'a'\nif (rootDir.exists()) { gradle.settingsEvaluated { project(':a').name = 'z' } }",
                "?@a",
            ),
            (
                "include 'a'\nif (System.getenv('NO_X')) { gradle.settingsEvaluated { project(':a').name = 'z' } }",
                "?@a",
            ),
            (
                "include 'a', 'b'\ngradle.settingsEvaluated { if (rootDir) return; project(':a').name = 'z' }",
                ":a@a :b@b",
            ),
            (
                "include 'a', 'b'\ngradle.settingsEvaluated { project(':b').name = 'y'; return; project(':a').name = 'z' }",
                ":a@a :y@b",
            ),
            (
                "include 'a', 'b'\ngradle.settingsEvaluated { project(':b').name = 'y'; if (rootDir.exists()) return; project(':a').name = 'z' }",
                "?@a :y@b",
            ),
            (
                "include 'a'\n['x'].each { n -> gradle.settingsEvaluated { project(':a').name = n } }",
                ":x@a",
            ),
            (
                "include 'a'\ngradle.settingsEvaluated { project(':a').projectDir = file('w') }\nproject(':a').projectDir = file('v')",
                ":a@w",
            ),
            ("def add = { include 'a' }\nadd()", ":a@a"),
            ("def add = { include it }\nadd('a')\nadd 'b'", ":a@a :b@b"),
            (
                "def add = { include 'x-' + it }\n['a', 'b'].each(add)",
                ":x-a@x-a :x-b@x-b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.each { it.name = 'z-' + it.name }.size()",
                ":z-a@a :z-b@b",
            ),
            (
                "include 'a'\ndef n = ['x', 'y'].each { include it }.first()\nproject(':a').name = n + 'z'",
                ":xz@a :x@x :y@y",
            ),
            (
                "include 'a', 'b', 'c'\nfor (p in rootProject.children) { if (p.name == 'b') { break }; p.name = 'z-' + p.name }",
                ":z-a@a :b@b :c@c",
            ),
            (
                "include 'a', 'b', 'c'\nfor (p in rootProject.children) { if (p.name == 'b') { continue }; p.name = 'z-' + p.name }",
                ":z-a@a :b@b :z-c@c",
            ),
            (
                "include 'a', 'b', 'c'\nrootProject.children.each { if (it.name == 'b') { return }; it.name = 'z-' + it.name }",
                ":z-a@a :b@b :z-c@c",
            ),
            (
                "include 'a', 'b', 'c'\nrootProject.children.each { p -> if (p.name == 'b') { p.name = 'y' } else { return } }\ninclude 'd'",
                ":a@a :y@b :c@c :d@d",
            ),
            (
                "include 'a', 'b'\ndef f() { for (p in rootProject.children) { if (p.name == 'a') { p.name = 'z'; return } } }\ninclude 'c'",
                ":a@a :b@b :c@c",
            ),
            (
                "include 'a', 'b'\ndef f(all) { for (p in all) { if (p.name == 'a') { p.name = 'z'; return }; p.name = 'y' } }\nf(rootProject.children)",
                ":z@a :b@b",
            ),
            ("def m = [:]\ninclude m ? 'a' : 'b'", ":b@b"),
            (
                "def m = [:]\nm.k = 'v'\ninclude m.isEmpty() ? 'a' : 'b'\ninclude m ? 'c' : 'd'",
                ":b@b :c@c",
            ),
            ("def l = []\ninclude l ? 'a' : 'b'", ":b@b"),
            (
                "def f(n, d) { include n; project(\":$n\").projectDir = file(d) }\ndef n = 'x'\nf('a', 'w')\ninclude n",
                ":a@w :x@x",
            ),
            (
                "def f(n) { n = n + 'z'; include n }\ndef n = 'x'\nf('a')\ninclude n",
                ":az@az :x@x",
            ),
            (
                "def f(a, b = 'y') { include a + b }\nf('a')\nf('a', 'b')",
                ":ay@ay :ab@ab",
            ),
            (
                "include 'a', 'b'\nrootProject.children.any { it.name = 'z-' + it.name }",
                ":z-a@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.find { it.name = 'z-' + it.name; it.name == 'z-a' }",
                ":z-a@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.every { it.name = 'z-' + it.name; false }",
                ":z-a@a :b@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.eachWithIndex { p, i -> p.name = \"z$i\" }",
                ":z0@a :z1@b",
            ),
            (
                "include 'a', 'b'\nproject(':a').name = 'z'\ninclude 'a'",
                ":z@a :b@b :a@a",
            ),
            (
                "include 'a:b'\nproject(':a').projectDir = file('w')\ninclude 'a:c'",
                ":a@w :a:b@a/b :a:c@w/c",
            ),
            (
                "include 'a:b'\nproject(':a').children.each { it.projectDir = file('w') }",
                ":a@a :a:b@w",
            ),
            (
                "include 'a'\nrootProject.name = 'r'\nproject(':a').name = rootProject.name + '-a'",
                ":r-a@a",
            ),
            (
                "include 'a'\ndef p = project(':a')\ndef q = p\nq.name = 'z'\np.projectDir = file(p.name)",
                ":z@z",
            ),
            (
                "def l = ['a']\ndef f(all) { all << 'b' }\nf(l)\nl.each { include it }",
                ":a@a :b@b",
            ),
            (
                "def l = ['a']\ndef k = l\nk << 'b'\nl.each { include it }",
                ":a@a :b@b",
            ),
            (
                "def l = ['a']\ndef k = l + ['b']\nk << 'c'\nl.each { include it }\ninclude k.join('-')",
                ":a@a :a-b-c@a-b-c",
            ),
            (
                "def m = [a: 'w']\ndef f(x) { x.a = 'v' }\nf(m)\ninclude 'a'\nproject(':a').projectDir = file(m.a)",
                ":a@v",
            ),
            ("def s = 'a'\ndef c = { include s }\ns = 'b'\nc()", ":b@b"),
            ("def c = { -> include 'a' }\ndef d = c\nd()", ":a@a"),
            (
                "include 'a'\ndef nm(p) { p.name = 'z' }\nrootProject.children.each { nm(it) }",
                ":z@a",
            ),
            (
                "include 'a'\nrootProject.children.each { p -> p.children.each { it.name = 'x' }; p.name = 'z' }",
                ":z@a",
            ),
            (
                "include 'a:b'\ndef walk(p) { p.children.each { it.name = 'x-' + it.name; walk(it) } }\nwalk(rootProject)",
                ":x-a@a :x-a:x-b@a/b",
            ),
            (
                "def x = 1\nif (x == 1) include 'a' else include 'b'\nif (x != 1) { include 'c' } else if (x == 1) { include 'd' } else { include 'e' }",
                ":a@a :d@d",
            ),
            (
                "include 'a'\nproject(':a').projectDir = new File(settingsDir, '../w')",
                ":a@outside",
            ),
            (
                "include 'a'\nproject(':a').projectDir = new File(rootDir.parentFile, 'w')",
                ":a@?",
            ),
            ("includeFlat 'a'", ":a@outside"),
            (
                "include 'a'\nproject(':a').projectDir = \"$rootDir/w\" as File",
                ":a@w",
            ),
            (
                "include 'a'\nassert project(':a').name == 'a'\nprintln project(':a')",
                ":a@a",
            ),
            ("@SuppressWarnings('x')\ndef n = 'a'\ninclude n", ":a@a"),
            (
                "include 'a'\ndef f = { project(':a').name = 'z' }\nObjects.requireNonNull(f)",
                "?@? ?@? ?@? ?@? ?@? ?@?",
            ),
            (
                "include 'a'\ndef f() { while (true) { return }; project(':a').name = 'z' }\nf()",
                "?@a",
            ),
            (
                "include 'a'\ndef f(p) { while (true) { return }; p.name = 'z' }\nf(project(':a'))",
                "?@a",
            ),
            (
                "include 'a'\ndef f(p) { try { return } finally { }; p.name = 'z' }\nf(project(':a'))",
                "?@a",
            ),
            (
                "ext.b = 'w'\n[1].each { def (a, b) = ['x']; include 'y' + b }",
                "",
            ),
            (
                "include 'a'\nclass P implements Plugin<Settings> { void apply(Settings s) { s.project(':a').name = 'z' } }\napply plugin: P",
                "?@?",
            ),
            (
                "def x = System.getProperty('no')\ninclude 'a'\nif (\"ab$x\".startsWith('abn')) { project(':a').name = 'z' }",
                "?@a",
            ),
            (
                "def x = System.getProperty('no')\ninclude 'a'\nif (\"${x}ab\".endsWith('lab')) { project(':a').name = 'z' }",
                "?@a",
            ),
            (
                "def s = 'a'\ninclude 'b'\nif (\"$s\".equals('a')) { project(':b').name = 'z' }",
                "?@b",
            ),
            (
                "def l = ['a', 'b']\ndef i = l.iterator()\ni.next()\ni.remove()\nl.each { include it }",
                "",
            ),
            (
                "def m = [a: 'x']\ndef ks = m.keySet()\nm.b = 'y'\nks.each { include it }",
                "",
            ),
            (
                "def m = [a: 'x']\nm[System.getProperty('java.version')] = 'y'\ninclude m.size() == 1 ? 'o' : 't'",
                "",
            ),
            (
                "include 'a'\ngetProperty('settings').project(':a').name = 'z'",
                "?@?",
            ),
            (
                "def l = ['a'] as Set\nl << 'a'\nl.add('a')\ninclude l.size() == 1 ? 'o' : 't'",
                ":o@o",
            ),
            (
                "def m = [a: 'x', b: 'y']\nm.values().remove('x')\nm.each { k, v -> include k }",
                "",
            ),
            (
                "def m = [a: 'x', b: 'y']\nm.entrySet().each { if (it.key == 'a') it.value = 'z' }\nm.each { k, v -> include v }",
                "",
            ),
            (
                "include 'a', 'b'\nrootProject.children.find { it.name =~ 'b' }.name = 'z'",
                "?@a ?@b",
            ),
            (
                "include 'a', 'b'\nrootProject.children.findAll { it.name =~ 'b' }.each { it.name = 'z' }",
                "?@a ?@b",
            ),
            (
                "include 'a'\nif (System.getenv('NO_X')) { include 'b' }\nrootProject.children.eachWithIndex { p, i -> p.name = \"z$i\" }\ninclude 'c'",
                "?@a ?@b :c@c",
            ),
            (
                "include 'a', 'b'\ndef n = 0\nrootProject.children.each { n++ }\ninclude \"x$n\"",
                ":a@a :b@b",
            ),
            (
                "include 'a'\ndef p = findProject(':b') ?: project(':a')\np.name = 'z'",
                "?@a",
            ),
            (
                "include 'a'\nif (findProject(':b') == null) { project(':a').name = 'z' }",
                "?@a",
            ),
            (
                "include 'a'\nif (project(':a')) { project(':a').name = 'z' }",
                ":z@a",
            ),
            (
                "include 'a', 'b'\ndef p = rootProject.children.find { it.name == 'b' }\nif (p) p.name = 'z'",
                ":a@a :z@b",
            ),
            ("def l = []\nif (!l) include 'a'", ":a@a"),
            (
                "include 'a'\ndef f(s, k) { if (k == 12) { project(':a').name = 'z' }; if (k < 20) { f(s + 'x', k + 1) } }\nf(System.getProperty('java.version'), 0)",
                "?@?",
            ),
            (
                "include 'a'\nEval.me('1')\nproject(':a').projectDir = file('w')\nproject(':a').name = 'q'\nEval.me('s', settings, \"s.project(':q').projectDir = new File(s.rootDir, 'v'); s.project(':q').name = 'z'\")",
                "?@? ?@?",
            ),
            ("include 'a'\napply { project(':a').name = 'z' }", "?@?"),
            (
                "include 'a'\nbuildCache { project(':a').name = 'z' }",
                "?@? ?@? ?@? ?@? ?@? ?@?",
            ),
            (
                "include 'a'\ndef f = { p, n = 'z' -> p.name = n }\nf(project(':a'))\nf(project(':z'), 'y')",
                ":y@a",
            ),
            (
                "include 'a'\ndef (n, d) = ['z', 'w']\nproject(':a').projectDir = file(d)\nproject(':a').name = n",
                ":z@w",
            ),
            (
                "include 'a'\ndef f(p) { if (System.getProperty('java.version')) { if (System.getProperty('java.home')) { return } }; p.name = 'z' }\nf(project(':a'))",
                "?@a",
            ),
            (
                "include 'a'\ndef f(p) { for (c in System.getProperty('java.version').toList()) { if (c != 'x') { return } }; p.name = 'z' }\nf(project(':a'))",
                "?@a",
            ),
            (
                "include 'a'\ndef f(p) { for (c in System.getProperty('java.version').toList()) { return }; p.name = 'z' }\nf(project(':a'))",
                "?@a",
            ),
            (
                "include 'a'\nif (System.getProperty('java.version')) { include 'b' }\ninclude 'c'\nfor (p in rootProject.children) { if (p.name == 'b') { break }; p.name = 'z-' + p.name }",
                ":z-a@a :b@b ?@c",
            ),
            (
                "include 'a', 'b'\nEval.me('s', settings, \"s.include('zz')\")\ninclude 'c'\nrootProject.children.eachWithIndex { p, i -> p.name = \"i$i\" }",
                "?@? ?@? ?@c",
            ),
            (
                "include 'a', 'b'\nEval.me('s', settings, \"s.project(':a').name = 'q'\")\ninclude 'a'\nproject(':a').name = 'r'\nEval.me('s', settings, \"s.project(':r').name = 't'\")",
                "?@? ?@? ?@?",
            ),
            (
                "include 'a'\nSystem.getProperty('no') && project(':a').setName('z')",
                "?@a",
            ),
            (
                "include 'a'\nSystem.getProperty('java.version') || project(':a').setName('z')",
                "?@a",
            ),
        ],
    );
}

/// The same in Kotlin.
#[test]
fn names_count_where_they_are_in_scope_in_kotlin() {
    check(
        true,
        "",
        "",
        &[
            (
                "listOf(\"lib-a\", \"lib-b\").forEach { include(it); project(\":$it\").name = it.substringAfter(\"lib-\") }",
                ":a@lib-a :b@lib-b",
            ),
            (
                "listOf(\"lib-a\", \"lib-b\").forEach { include(it); project(\":$it\").name = it.removeSurrounding(\"l\", \"a\") }",
                "?@lib-a ?@lib-b",
            ),
            (
                "listOf(\"lib-a\").forEach { include(it); project(\":$it\").name = it.removeRange(0, 4) }",
                "?@lib-a",
            ),
            (
                "listOf(\"lib-a\").forEach { include(it); project(\":$it\").name = it.substringAfter(\"x\", \"none\") }",
                "?@lib-a",
            ),
            (
                "listOf(\"lib-a\").forEach { include(it); project(\":$it\").name = it.substringBeforeLast(\"-\", \"none\") }",
                "?@lib-a",
            ),
            (
                "val base = \"x\"\nif (true) { val base = \"y\"; include(base) }\ninclude(base)",
                ":y@y :x@x",
            ),
            (
                "val base by extra(\"x\")\nif (true) { val base = \"y\"; include(base) }\ninclude(base)",
                ":y@y",
            ),
            (
                "extra[\"base\"] = \"x\"\nlistOf(1).forEach { val base = \"y\"; include(base) }\ninclude(extra[\"base\"] as String)",
                ":y@y :x@x",
            ),
            (
                "fun f(base: String) { include(base) }\nval base = \"x\"\nf(\"y\")\ninclude(base)",
                ":y@y :x@x",
            ),
            (
                "fun f() { val base = \"y\"; include(base) }\nval base = \"x\"\nf()\ninclude(base)",
                ":y@y :x@x",
            ),
            (
                "var base = \"x\"\nfun f() { base = \"y\" }\nf()\ninclude(base)",
                ":y@y",
            ),
            (
                "include(\"a\")\nfun f(p: ProjectDescriptor) { with(p) { name = \"z\"; projectDir = file(\"w\") } }\nf(project(\":a\"))",
                ":z@w",
            ),
            (
                "fun mod(n: String, d: String) { include(n); project(\":$n\").apply { name = \"q-$n\"; projectDir = file(d) } }\nmod(\"a\", \"w/a\")",
                ":q-a@w/a",
            ),
            (
                "include(\"a\")\nwith(project(\":a\")) { name = \"z\"; projectDir = file(\"w\") }",
                ":z@w",
            ),
            (
                "include(\"a\")\nproject(\":a\").run { name = \"z\"; projectDir = file(\"w\") }",
                ":z@w",
            ),
            (
                "include(\"a\")\nval name = \"x\"\nproject(\":a\").apply { projectDir = file(\"w/$name\") }",
                ":a@w/a",
            ),
            (
                "include(\"a\")\nlistOf(1).forEach { val name = \"x\"; project(\":a\").apply { projectDir = file(\"w/$name\") } }",
                ":a@w/x",
            ),
            (
                "include(\"a\")\nlistOf(1).forEach { val name = \"x\"; project(\":a\").apply { this.name = name } }",
                ":x@a",
            ),
            ("include(\"a\")\nproject(\":a\").name += \"-z\"", ":a-z@a"),
            ("include(\"a\\u002db\")", ":a-b@a-b"),
            (
                "include(\"a\", \"b\")\ngradle.settingsEvaluated { if (rootDir.exists()) return@settingsEvaluated; project(\":a\").name = \"z\" }",
                "?@a :b@b",
            ),
            (
                "include(\"a\")\nif (rootDir.exists()) { gradle.settingsEvaluated { project(\":a\").name = \"z\" } }",
                "?@a",
            ),
            ("val add = { n: String -> include(n) }\nadd(\"a\")", ":a@a"),
            (
                "val add: (String, String) -> Unit = { n, d -> include(n); project(\":$n\").projectDir = file(d) }\nadd(\"a\", \"w\")",
                ":a@w",
            ),
            ("val add = { include(\"a\") }\nadd()", ":a@a"),
            (
                "include(\"a\", \"b\", \"c\")\nfor (p in rootProject.children) { if (p.name == \"b\") break; p.name = \"z-\" + p.name }",
                ":z-a@a :b@b :c@c",
            ),
            (
                "include(\"a\", \"b\", \"c\")\nfor (p in rootProject.children) { if (p.name == \"b\") continue; p.name = \"z-\" + p.name }",
                ":z-a@a :b@b :z-c@c",
            ),
            (
                "include(\"a\", \"b\", \"c\")\nrootProject.children.forEach { if (it.name == \"b\") return@forEach; it.name = \"z-\" + it.name }",
                ":z-a@a :b@b :z-c@c",
            ),
            (
                "include(\"a\", \"b\")\nrun { rootProject.children.forEach { if (it.name == \"a\") return@run; it.name = \"z\" } }",
                ":a@a :b@b",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.any { it.name = \"z-\" + it.name; true }",
                ":z-a@a :b@b",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.forEachIndexed { i, p -> p.name = \"z$i\" }",
                ":z0@a :z1@b",
            ),
            (
                "val m = mutableMapOf<String, String>()\nm[\"k\"] = \"v\"\ninclude(if (m.isEmpty()) \"a\" else \"b\")",
                ":b@b",
            ),
            (
                "fun f(n: String, d: String = \"w\") { include(n); project(\":$n\").projectDir = file(d) }\nf(\"a\")\nf(d = \"v\", n = \"b\")",
                ":a@w :b@v",
            ),
            ("fun String.mod() { include(this) }\n\"a\".mod()", ":a@a"),
            (
                "fun Settings.mod(n: String) { include(n) }\nmod(\"a\")\nsettings.mod(\"b\")",
                ":a@a :b@b",
            ),
            (
                "val String.dir get() = file(\"w/$this\")\ninclude(\"a\")\nproject(\":a\").projectDir = \"a\".dir",
                ":a@w/a",
            ),
            (
                "val names = mutableListOf(\"a\")\nnames += \"b\"\nnames.add(\"c\")\ninclude(*names.toTypedArray())",
                ":a@a :b@b :c@c",
            ),
            (
                "var all = listOf(\"a\")\nall += \"b\"\nall.forEach(::include)",
                ":a@a :b@b",
            ),
            (
                "val (n, d) = listOf(\"a\", \"w\")\ninclude(n)\nproject(\":$n\").projectDir = file(d)",
                ":a@w",
            ),
            (
                "mapOf(\"a\" to \"w\").forEach { (n, d) -> include(n); project(\":$n\").projectDir = file(d) }",
                ":a@w",
            ),
            (
                "for ((n, d) in mapOf(\"a\" to \"w\")) { include(n); project(\":$n\").projectDir = file(d) }",
                ":a@w",
            ),
            (
                "include(\"a\")\nrootProject.children.single { it.name == \"a\" }.name = \"z\"",
                ":z@a",
            ),
            (
                "include(\"a\")\nproject(\":a\").projectDir = rootDir.resolve(\"w\").resolve(\"v\")",
                ":a@w/v",
            ),
            (
                "include(\"a\", \"b\")\nfun walk(p: ProjectDescriptor) { p.children.forEach { it.name = \"x-\" + it.name; walk(it) } }\nwalk(rootProject)",
                ":x-a@a :x-b@b",
            ),
            ("@Suppress(\"x\")\nval n = \"a\"\ninclude(n)", ":a@a"),
            (
                "include(\"a\")\nfun f() { val k = if (System.getenv(\"NO_X\") != null) return else 1; println(k); project(\":a\").name = \"z\" }\nf()",
                "?@a",
            ),
            (
                "include(\"a\")\nval x by lazy { project(\":a\").name = \"z\"; \"q\" }\ninclude(x)",
                "?@? ?@? ?@? ?@? ?@? ?@?",
            ),
            (
                "include(\"a\")\nval s: String? = System.getenv(\"NO_X\")\nval k = if (s == null) \"k\" else throw Exception()\nproject(\":a\").name = \"z\"",
                ":z@a",
            ),
            ("run { fun f() { include(\"a\") }; f() }", ":a@a"),
            (
                "include(\"a\")\nfun f(n: String?) { val m = n ?: return; project(\":a\").name = m }\nf(System.getenv(\"NO_X\"))",
                "?@a",
            ),
            (
                "include(\"a\")\nfun f(n: String?) { val m = n ?: return; project(\":a\").name = m }\nf(\"z\")",
                ":z@a",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.first { it.name == \"b\" }.name = \"z\"",
                ":a@a :z@b",
            ),
            (
                "include(\"a\", \"b\")\nrootProject.children.first { it.name.length == 1 }.name = \"z\"",
                ":z@a :b@b",
            ),
            (
                "val base = \"x\"\nval f = { base: String -> include(base) }\nf(\"y\")\ninclude(base)",
                ":y@y :x@x",
            ),
            (
                "val l = mutableListOf(\"a\")\nval s = l.toMutableSet()\ns.add(\"a\")\ns.add(\"b\")\ns.forEach { include(it) }",
                ":a@a :b@b",
            ),
            (
                "val l = mutableListOf(\"a\", \"b\")\nval k = l.asIterable()\nl.removeAt(0)\nk.forEach { include(it) }",
                "",
            ),
            (
                "include(\"a\")\ncheck(true) { project(\":a\").name = \"z\"; \"x\" }",
                "?@? ?@? ?@? ?@? ?@? ?@?",
            ),
            (
                "include(\"a\")\nrequire(rootDir.exists()) { project(\":a\").projectDir = file(\"w\"); \"x\" }",
                ":a@w|a",
            ),
            (
                "include(\"a\")\nbuildCache { project(\":a\").name = \"z\" }",
                "?@? ?@? ?@? ?@? ?@? ?@?",
            ),
            (
                "include(\"a\")\nfun f() { listOf(1).onEach { if (System.getProperty(\"java.version\") != null) return }.also { project(\":a\").name = \"z\" } }\nf()",
                "?@a",
            ),
            (
                "include(\"a\")\nfun f() { listOf(1).forEach { if (System.getProperty(\"java.version\") != null) return }; project(\":a\").name = \"z\" }\nf()",
                "?@a",
            ),
        ],
    );
}

/// Arguments and elements that a `*` spreads, lines that a `\` joins, `; else`,
/// what is taken out of a list, functions, and members that are called as words
/// of the language.
#[test]
fn what_only_a_token_tells_apart_is_read() {
    check(
        false,
        "",
        "",
        &[
            ("def l=['p','q']\ninclude(*l)", ":p@p :q@q"),
            (
                "def l=['p','q']\ninclude('r', *l, 's')",
                ":r@r :p@p :q@q :s@s",
            ),
            ("def f(a, b) { include b }\ndef l=['p','q']\nf(*l)", ":q@q"),
            (
                "def f(a, b, c) { include c }\ndef l=['p','q']\nf('r', *l)",
                ":q@q",
            ),
            (
                "def f(String... all) { all.each { include it } }\nf('p','q')",
                ":p@p :q@q",
            ),
            (
                "def f(String... all) { include all.size() == 2 ? 'p' : 'q' }\nf('p','q')",
                ":p@p",
            ),
            (
                "def f(a, String... all) { all.each { include it } }\nf('p','q','r')",
                ":q@q :r@r",
            ),
            (
                "def f(a, String... all) { include all.size() == 0 ? 'p' : 'q' }\nf('r')",
                ":p@p",
            ),
            (
                "def f(String... all) { all.each { include it } }\ndef l=['p','q']\nf(*l)",
                ":p@p :q@q",
            ),
            (
                "def f = { a, b -> include b }\ndef l=['p','q']\nf(*l)",
                ":q@q",
            ),
            ("def f(a, b = 'q') { include b }\nf(*['p'])", ":q@q"),
            (
                "def f(a) { include a }\ndef f(a, b) { include b }\nf(*['p','q'])",
                ":q@q",
            ),
            (
                "def a=['p','q']\n[*a, 'r'].each { include it }",
                ":p@p :q@q :r@r",
            ),
            ("def a=['p','q']\ndef b=['r', *a]\ninclude b[1]", ":p@p"),
            (
                "def a=['p','q']\ndef b=[*a, *a]\ninclude b.size() == 4 ? 'r' : 's'",
                ":r@r",
            ),
            (
                "def a=null\ndef b=['p', *[]]\nb.each { include it }",
                ":p@p",
            ),
            ("include 'p', \\\n 'q'", ":p@p :q@q"),
            ("include 'p' \\\n, 'q'", ":p@p :q@q"),
            (
                "def x = 'p' \\\n + 'q'\ninclude x == 'pq' ? 'r' : 's'",
                ":r@r",
            ),
            ("if (true) \\\n include 'p'\ninclude 'q'", ":p@p :q@q"),
            ("include \\\n 'p'\ninclude 'q'", ":p@p :q@q"),
            ("if (true) include 'p'; else include 'q'", ":p@p"),
            ("if (false) include 'p'; else include 'q'", ":q@q"),
            (
                "if (false) include 'p'; else if (true) include 'q'; else include 'r'",
                ":q@q",
            ),
            ("if (false) { include 'p' }; else { include 'q' }", ":q@q"),
            (
                "['p','q'].each { if (it == 'p') include it; else include 'r' }",
                ":p@p :r@r",
            ),
            (
                "def a=['p','q','r']\n(a - ['q']).each { include it }",
                ":p@p :r@r",
            ),
            (
                "def a=['p','q','r']\n(a - 'q').each { include it }",
                ":p@p :r@r",
            ),
            (
                "def a=['p','q','q','r']\n(a - 'q').each { include it }",
                ":p@p :r@r",
            ),
            (
                "def a=['p','q']\ndef b = a - ['q']\ninclude a.size() == 2 ? 'r' : 's'",
                ":r@r",
            ),
            ("def a=['p','q']\na -= 'p'\na.each { include it }", ":q@q"),
            (
                "def a=['p','q'] as Set\n(a - ['p']).each { include it }",
                ":q@q",
            ),
            (
                "def a=['p','q','r']\n(a - ['q'] - 'r').each { include it }",
                ":p@p",
            ),
            (
                "def a=['p','q','r']\na.minus(['q','r']).each { include it }",
                ":p@p",
            ),
            (
                "def a=['p','q']\ndef b=['q','r']\n(a + b - ['q']).each { include it }",
                ":p@p :r@r",
            ),
            (
                "def x = 'p'\ndef f() { try { include x } catch (Exception e) { include 'q' } }\nf()",
                ":q@q",
            ),
            ("ext.x = 'p'\ndef f() { include x }\nf()", ":p@p"),
            ("def x = 'p'\ndef f = { include x }\nf()", ":p@p"),
            ("def x = 'p'\ndef f(x) { include x }\nf('q')", ":q@q"),
            (
                "def x = 'p'\ndef f() { def x = 'q'; include x }\nf()\ninclude x",
                ":q@q :p@p",
            ),
            ("def x = 'p'\ndef f = { x = 'q' }\nf()\ninclude x", ":q@q"),
            (
                "def m=[if: 'p', else: 'q']\ninclude m.if, m.else",
                ":p@p :q@q",
            ),
            (
                "class X { def a(x) { x() } ; def 'else'(c) { c() } }\nnew X().else { include 'p' }\ninclude 'q'",
                ":p@p :q@q",
            ),
            (
                "def m=[return: 'p']\ninclude m.return\ninclude 'q'",
                ":p@p :q@q",
            ),
            (
                "def m=[while: 'p', do: 'q', try: 'r']\ninclude m.while\ninclude m.do\ninclude m.try",
                ":p@p :q@q :r@r",
            ),
            (
                "def m=[switch: 'p', case: 'q', default: 'r', in: 's', new: 't']\ninclude m.switch, m.case, m.default, m.in, m.new",
                ":p@p :q@q :r@r :s@s :t@t",
            ),
            (
                "def m=[def: 'p', as: 'q']\ninclude m.def\ninclude m.as",
                ":p@p :q@q",
            ),
        ],
    );
    check(
        true,
        "",
        "",
        &[
            (
                "fun f(vararg all: String) { all.forEach { include(it) } }\nf(\"p\", \"q\")",
                ":p@p :q@q",
            ),
            (
                "fun f(a: String, vararg all: String) { all.forEach { include(it) } }\nf(\"p\", \"q\", \"r\")",
                ":q@q :r@r",
            ),
            (
                "fun f(vararg all: String) { include(if (all.size == 2) \"p\" else \"q\") }\nf(\"p\", \"q\")",
                ":p@p",
            ),
            ("val l = arrayOf(\"p\", \"q\")\ninclude(*l)", ":p@p :q@q"),
            (
                "val l = arrayOf(\"p\", \"q\")\ninclude(\"r\", *l)",
                ":r@r :p@p :q@q",
            ),
            (
                "fun f(vararg all: String) { all.forEach { include(it) } }\nval l = arrayOf(\"p\", \"q\")\nf(*l)",
                ":p@p :q@q",
            ),
            (
                "val l = listOf(\"p\", \"q\", \"r\")\n(l - \"q\").forEach { include(it) }",
                ":p@p :r@r",
            ),
            (
                "val l = listOf(\"p\", \"q\", \"q\")\n(l - \"q\").forEach { include(it) }",
                ":p@p :q@q",
            ),
            (
                "val l = listOf(\"p\", \"q\", \"r\")\n(l - listOf(\"q\", \"r\")).forEach { include(it) }",
                ":p@p",
            ),
            ("if (false) include(\"p\"); else include(\"q\")", ":q@q"),
            (
                "if (true) { include(\"p\") }; else { include(\"q\") }",
                ":p@p",
            ),
            (
                "var x = \"p\"\nfun f() { x = \"q\" }\nf()\ninclude(x)",
                ":q@q",
            ),
            ("val x = \"p\"\nfun f() { include(x) }\nf()", ":p@p"),
        ],
    );
}

/// A list, a map or a property that is changed where that may not be run, and a
/// function that does not see a variable of the script.
#[test]
fn what_may_be_changed_is_not_known() {
    check(
        false,
        "",
        "",
        &[
            ("def b=[*('p'..'q')]\nb.each { include it }", ""),
            (
                "@groovy.transform.Field def x = 'p'\ndef f() { include x }\nf()",
                "",
            ),
            (
                "def m=[if: { it }, for: 'q']\ninclude m.if('p')\ninclude m.for",
                "",
            ),
            (
                "def l=['p']\nif (System.getenv('NOPE')) l << 'q'\nl.each { include it }",
                "",
            ),
            (
                "def l=['p']\nif (System.getenv('NOPE')) l = ['q']\nl.each { include it }",
                "",
            ),
            (
                "def m=[a:'p']\nif (System.getenv('NOPE')) m.a = 'q'\ninclude m.a",
                "",
            ),
            (
                "def m=[a:'p']\nif (System.getenv('NOPE')) m.b = 'q'\ninclude m.a",
                "",
            ),
            (
                "ext.x='p'\nif (System.getenv('NOPE')) ext.x = 'q'\ninclude x",
                "",
            ),
            (
                "ext.x=['p']\nif (System.getenv('NOPE')) x << 'q'\nx.each { include it }",
                "",
            ),
            (
                "def l=['p','q']\nif (System.getenv('NOPE')) l.remove('q')\nl.each { include it }",
                "",
            ),
            (
                "def l=['p']\ndef k=l\nif (System.getenv('NOPE')) k.add('q')\nl.each { include it }",
                "",
            ),
            (
                "gradle.ext.x='p'\nif (System.getenv('NOPE')) gradle.ext.x = 'q'\ninclude gradle.ext.x",
                "",
            ),
            (
                "def l=['p']\nif (System.getenv('NOPE')) { l.clear() }\ndef k = l.size() == 1 ? 'r' : 's'\ninclude k",
                "",
            ),
        ],
    );
    check(
        true,
        "",
        "",
        &[
            (
                "fun f(vararg all: String, last: String) { include(last) }\nf(\"p\", \"q\", last = \"r\")",
                "",
            ),
            (
                "val l = mutableListOf(\"p\")\nif (System.getenv(\"NOPE\") != null) l.add(\"q\")\nl.forEach { include(it) }",
                "",
            ),
            (
                "val m = mutableMapOf(\"a\" to \"p\")\nif (System.getenv(\"NOPE\") != null) m[\"a\"] = \"q\"\ninclude(m[\"a\"]!!)",
                "",
            ),
            (
                "class X { fun `else`(f: () -> Unit) { f() } ; val `if` = \"q\" }\nX().`else` { include(\"p\") }\ninclude(X().`if`)",
                ":p@p",
            ),
        ],
    );
}
