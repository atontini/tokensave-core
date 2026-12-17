//! Extension members count towards the type they extend: C# extension
//! methods (`this T x`) and the members of Swift `extension` declarations are
//! linked to their type with `reopens` edges, and `get_god_classes` folds them
//! into that type's member counts.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, Node};

async fn init_temp_repo(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        let full = dir.path().join(name);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write fixture file");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

/// `(source name, target name)` for every `reopens` edge.
async fn reopens(ts: &TokenSave) -> Vec<(String, String)> {
    let nodes: Vec<Node> = ts.get_all_nodes().await.expect("nodes");
    let name = |id: &str| {
        nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| format!("{}:{}", n.kind.as_str(), n.name))
            .unwrap_or_else(|| id.to_string())
    };
    let mut out: Vec<(String, String)> = ts
        .db()
        .get_edges_by_kind(EdgeKind::Reopens)
        .await
        .expect("reopens edges")
        .iter()
        .map(|e| (name(&e.source), name(&e.target)))
        .collect();
    out.sort();
    out
}

async fn god_row(ts: &TokenSave, type_name: &str) -> Option<(u64, u64, u64)> {
    ts.get_god_classes(None, 100)
        .await
        .expect("god classes")
        .into_iter()
        .find(|(n, _, _, _)| n.name == type_name)
        .map(|(_, methods, fields, total)| (methods, fields, total))
}

const CS_COMPANY: &str = r#"
namespace App.Models;

public class Company
{
    public int Id { get; set; }
    public string Name { get; set; }
    private int _rev;
    public void Touch() { _rev++; }
}
"#;

const CS_EXTENSIONS: &str = r#"
using App.Models;

namespace App.Extensions;

public static class CompanyExtensions
{
    public static string ToDto(this Company entity) => entity.Name;
    public static void Apply(this Company? entity, int rev) { }
    public static T Echo<T>(this T value) => value;
    public static int Helper(Company entity) => entity.Id;
}
"#;

#[tokio::test]
async fn csharp_extension_methods_link_to_receiver_type() {
    let (_dir, ts) = init_temp_repo(&[
        ("src/Company.cs", CS_COMPANY),
        ("src/CompanyExtensions.cs", CS_EXTENSIONS),
    ])
    .await;

    let edges = reopens(&ts).await;
    assert!(
        edges.contains(&("method:ToDto".into(), "class:Company".into())),
        "`this Company` must link ToDto to Company: {edges:?}"
    );
    assert!(
        edges.contains(&("method:Apply".into(), "class:Company".into())),
        "a nullable receiver `this Company?` must link too: {edges:?}"
    );
    assert!(
        !edges
            .iter()
            .any(|(s, _)| s == "method:Echo" || s == "method:Helper"),
        "a generic receiver or a plain static method is no extension of a type: {edges:?}"
    );
}

#[tokio::test]
async fn csharp_god_class_counts_extension_methods_and_properties() {
    let (_dir, ts) = init_temp_repo(&[
        ("src/Company.cs", CS_COMPANY),
        ("src/CompanyExtensions.cs", CS_EXTENSIONS),
    ])
    .await;

    // Own members: Touch + Id + Name + _rev; extension methods: ToDto + Apply.
    let (methods, fields, total) = god_row(&ts, "Company").await.expect("Company ranked");
    assert_eq!(methods, 3, "Touch, ToDto and Apply are methods of Company");
    assert_eq!(
        fields, 3,
        "properties Id and Name and field _rev are counted as fields"
    );
    assert_eq!(total, 6);
}

const SWIFT_MODEL: &str = r#"
final class WorkbenchModel {
    var title: String = ""
    func open() {}
}
"#;

const SWIFT_EXTENSIONS: &str = r#"
extension WorkbenchModel {
    var isEmpty: Bool { title.isEmpty }
    func close() {}
    func save() {}
}

private extension WorkbenchModel {
    func reset() {}
}

extension String {
    func shout() -> String { uppercased() }
}
"#;

#[tokio::test]
async fn swift_extensions_link_to_extended_type() {
    let (_dir, ts) = init_temp_repo(&[
        ("Sources/App/WorkbenchModel.swift", SWIFT_MODEL),
        ("Sources/App/WorkbenchModel+Actions.swift", SWIFT_EXTENSIONS),
    ])
    .await;

    let edges = reopens(&ts).await;
    let to_model = edges
        .iter()
        .filter(|(s, t)| s == "extension:WorkbenchModel" && t == "class:WorkbenchModel")
        .count();
    assert_eq!(
        to_model, 2,
        "both extensions must reopen WorkbenchModel: {edges:?}"
    );
    assert!(
        !edges.iter().any(|(_, t)| t.ends_with(":String")),
        "an extension of an unindexed type must stay unresolved: {edges:?}"
    );
}

#[tokio::test]
async fn swift_god_class_counts_extension_members() {
    let (_dir, ts) = init_temp_repo(&[
        ("Sources/App/WorkbenchModel.swift", SWIFT_MODEL),
        ("Sources/App/WorkbenchModel+Actions.swift", SWIFT_EXTENSIONS),
    ])
    .await;

    // Own: title + open; extensions: isEmpty + close + save + reset.
    let (methods, _fields, total) = god_row(&ts, "WorkbenchModel")
        .await
        .expect("WorkbenchModel ranked");
    assert_eq!(
        methods, 4,
        "open, close, save and reset are methods of WorkbenchModel"
    );
    assert_eq!(total, 6);
}

const CS_PARTIAL_A: &str = r#"
namespace App;
public partial class Cart
{
    public void Add() {}
    public void Remove() {}
}
"#;

const CS_PARTIAL_B: &str = r#"
namespace App;
public partial class Cart
{
    public void Clear() {}
}
"#;

#[tokio::test]
async fn csharp_god_class_merges_partial_parts() {
    let (_dir, ts) = init_temp_repo(&[
        ("src/a/Cart.cs", CS_PARTIAL_A),
        ("src/b/Cart.cs", CS_PARTIAL_B),
    ])
    .await;

    let rows: Vec<_> = ts
        .get_god_classes(None, 100)
        .await
        .expect("god classes")
        .into_iter()
        .filter(|(n, _, _, _)| n.name == "Cart")
        .collect();
    assert_eq!(
        rows.len(),
        1,
        "a partial type is ranked once, through its canonical part"
    );
    assert_eq!(
        rows[0].1, 3,
        "Add, Remove and Clear are all methods of Cart"
    );
    let filtered = ts
        .get_god_classes(Some("src/b/"), 100)
        .await
        .expect("god classes filtered to the second part");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].0.id, rows[0].0.id);
    assert_eq!(filtered[0].1, 3);
}
