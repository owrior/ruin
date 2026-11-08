//! `index` blocks beyond `columns`: `key` blocks, `using`, `include`, `where` and
//! `nulls_distinct` (docs/design/rich-indexes.md).

use ruin_core::{IndexMethod, KeyPart, NullsOrder};

fn table(index: &str) -> String {
    format!(
        "table \"t\" {{\n  column \"a\" {{ type = text }}\n  column \"b\" {{ type = int }}\n  column \"gone\" {{ type = timestamp }}\n\n{index}\n}}\n"
    )
}

#[test]
fn key_blocks_parse_and_print_back() {
    let src = table(
        r#"  index "rich" {
    unique         = true
    using          = btree
    include        = [column.b]
    where          = sql("gone IS NULL")
    nulls_distinct = false
    key { expr = sql("lower(a)") }
    key {
      column    = column.b
      desc      = true
      nulls     = last
      opclass   = "int4_ops"
      collation = "C"
    }
    key {
      column = column.a
      prefix = 8
    }
  }"#,
    );
    let schema = ruin_hcl::parse_str(&src).unwrap();
    let index = &schema.tables["t"].indexes["rich"];
    assert!(index.unique && !index.nulls_distinct);
    assert_eq!(index.using, IndexMethod::BTree);
    assert_eq!(index.include, ["b"]);
    assert_eq!(index.predicate.as_deref(), Some("gone IS NULL"));
    assert_eq!(index.keys[0].part, KeyPart::Expr("lower(a)".into()));
    assert!(index.keys[1].desc);
    // DESC NULLS LAST is not the default for a descending key, so it is kept.
    assert_eq!(index.keys[1].nulls, Some(NullsOrder::Last));
    assert_eq!(index.keys[1].opclass.as_deref(), Some("int4_ops"));
    assert_eq!(index.keys[2].prefix, Some(8));
    assert_eq!(index.referenced_columns(), ["a", "b", "gone"]);

    let printed = ruin_hcl::to_hcl(&schema);
    let again = ruin_hcl::parse_str(&printed).unwrap_or_else(|e| panic!("{e}\n{printed}"));
    assert_eq!(again.tables["t"].indexes["rich"], *index, "{printed}");
}

#[test]
fn default_nulls_order_is_not_stored() {
    let src = table(
        "  index \"i\" {\n    key {\n      column = column.b\n      desc   = true\n      nulls  = first\n    }\n  }",
    );
    let schema = ruin_hcl::parse_str(&src).unwrap();
    assert_eq!(schema.tables["t"].indexes["i"].keys[0].nulls, None);
}

#[test]
fn plain_keys_print_as_columns() {
    let src = table("  index \"i\" {\n    using   = gin\n    columns = [column.a]\n  }");
    let printed = ruin_hcl::to_hcl(&ruin_hcl::parse_str(&src).unwrap());
    assert!(
        printed.contains("  index \"i\" {\n    columns = [column.a]\n    using   = gin\n  }"),
        "{printed}"
    );
}

#[test]
fn malformed_index_blocks_are_refused() {
    for (index, message) in [
        (
            "columns = [column.a]\n    key { column = column.a }",
            "use either `columns` or `key` blocks, not both",
        ),
        ("unique = true", "needs `columns` or `key` blocks"),
        (
            "key {\n      column = column.a\n      expr = sql(\"a\")\n    }",
            "key 1: use either `column` or `expr`, not both",
        ),
        ("key { desc = true }", "key 1: needs `column` or `expr`"),
        ("using = btrie\n    columns = [column.a]", "unknown index method `btrie`"),
        ("key {\n      column = column.a\n      nulls = middle\n    }", "`nulls` must be first or last"),
        (
            "key {\n      column = column.a\n      prefix = 0\n    }",
            "`prefix` must be a positive whole number",
        ),
        ("key {\n      column = column.a\n      sort = 1\n    }", "unknown attribute `sort`"),
    ] {
        let src = table(&format!("  index \"i\" {{\n    {index}\n  }}"));
        let err = ruin_hcl::parse_str(&src).map(|_| ()).expect_err(index).to_string();
        assert!(err.contains(message), "{index}: {err}");
    }
}
