use mai_runtime::{
    file_mutations::{register_run_file_tools, RunFiles},
    validate_arguments,
    workspace_tools::{register_workspace_reads, Workspace},
    Registry,
};
use serde_json::{json, Value};
use std::{io::Write, path::Path, sync::Arc};
fn office(path: &Path, entries: &[(&str, &str)]) {
    let f = std::fs::File::create(path).unwrap();
    let mut z = zip::ZipWriter::new(f);
    for (name, content) in entries {
        z.start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        z.write_all(content.as_bytes()).unwrap();
    }
    z.finish().unwrap();
}
async fn invoke(dir: &Path, name: &str, args: Value) -> Result<Value, String> {
    let ws = Workspace::new(dir)?;
    let scope = Arc::new(RunFiles::new(ws.clone())?);
    let mut registry = Registry::new();
    register_workspace_reads(&mut registry, &ws)?;
    register_run_file_tools(&mut registry, &scope)?;
    let tool = registry.take(name).ok_or("missing tool")?;
    validate_arguments(&tool.schema.parameters, &args)?;
    let result = (tool.invoke)(args).await;
    scope.cleanup()?;
    result
}
#[tokio::test]
async fn docx_operations_are_atomic_unicode_safe_and_preserve_other_members() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.docx");
    office(
        &p,
        &[
            (
                "word/document.xml",
                r#"<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:keepNext/></w:pPr><w:r><w:t>old</w:t></w:r></w:p><w:tbl><w:tr><w:tc><w:tcPr/><w:p><w:r><w:t>cell</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#,
            ),
            ("custom/untouched", "preserve exactly"),
        ],
    );
    invoke(d.path(),"document_edit",json!({"path":"a.docx","action":{"operation":"docx_set_paragraph","paragraph":1,"text":"한글 <new> & text"}})).await.unwrap();
    invoke(d.path(),"document_edit",json!({"path":"a.docx","action":{"operation":"docx_set_table_cell","table":1,"row":1,"column":1,"text":"바뀐 셀"},"output_path":"copy.docx"})).await.unwrap();
    let v = invoke(d.path(), "document_read", json!({"path":"copy.docx"}))
        .await
        .unwrap();
    assert!(v["text"].as_str().unwrap().contains("한글 <new> & text"));
    assert!(v["text"].as_str().unwrap().contains("바뀐 셀"));
    let before = std::fs::read(&p).unwrap();
    assert!(invoke(d.path(),"document_edit",json!({"path":"a.docx","action":{"operation":"docx_set_paragraph","paragraph":99,"text":"no"}})).await.is_err());
    assert_eq!(std::fs::read(&p).unwrap(), before);
    let mut z = zip::ZipArchive::new(std::fs::File::open(&p).unwrap()).unwrap();
    let mut bytes = String::new();
    std::io::Read::read_to_string(&mut z.by_name("custom/untouched").unwrap(), &mut bytes).unwrap();
    assert_eq!(bytes, "preserve exactly");
}
#[tokio::test]
async fn csv_edits_preserve_quoted_cells_bom_and_declared_encoding() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("a.csv"),
        "\u{feff}head,\"embedded, comma\"\r\n1,2\r\n",
    )
    .unwrap();
    invoke(d.path(),"document_edit",json!({"path":"a.csv","action":{"operation":"csv_set_cell","row":2,"column":2,"value":"한글,값"}})).await.unwrap();
    let v = invoke(d.path(), "document_read", json!({"path":"a.csv"}))
        .await
        .unwrap();
    assert!(v["text"].as_str().unwrap().contains("한글,값"));
    assert!(std::fs::read(d.path().join("a.csv"))
        .unwrap()
        .starts_with(b"\xef\xbb\xbf"));
    let (bytes, _, error) = encoding_rs::EUC_KR.encode("가,나\n1,2\n");
    assert!(!error);
    std::fs::write(d.path().join("k.csv"), bytes).unwrap();
    let result = invoke(
        d.path(),
        "document_read",
        json!({"path":"k.csv","encoding":"cp949"}),
    )
    .await
    .unwrap();
    assert!(result["text"].as_str().unwrap().contains("가\t나"));
    assert!(invoke(
        d.path(),
        "document_read",
        json!({"path":"k.csv","encoding":"utf-8"})
    )
    .await
    .is_err());
}
#[tokio::test]
async fn nested_action_schema_rejects_unknown_or_incompatible_fields_before_writing() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("a.csv");
    std::fs::write(&p, "a,b\n").unwrap();
    let before = std::fs::read(&p).unwrap();
    for action in [
        json!({"operation":"csv_set_cell","row":1,"column":1,"value":"x","invented":true}),
        json!({"operation":"pdf_rotate_page","page":1,"degrees":45}),
        json!({"operation":"csv_set_cell","row":0,"column":1,"value":"x"}),
        json!({"operation":"xlsx_set_cell","sheet":"s","cell":"A1","value":[]}),
    ] {
        assert!(invoke(
            d.path(),
            "document_edit",
            json!({"path":"a.csv","action":action})
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(&p).unwrap(), before);
    }
}
#[tokio::test]
async fn owner_access_and_confined_trial_access_have_separate_path_contracts() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let outside = d.path().join("outside.txt");
    std::fs::write(&outside, "owner file").unwrap();
    let mut owner = Registry::new();
    register_workspace_reads(&mut owner, &Workspace::owner(&root).unwrap()).unwrap();
    let tool = owner.take("document_read").unwrap();
    assert_eq!(
        (tool.invoke)(json!({"path":outside})).await.unwrap()["content"],
        "owner file"
    );
    assert!(invoke(&root, "document_read", json!({"path":outside}))
        .await
        .is_err());
}
