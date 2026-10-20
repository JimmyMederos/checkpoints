use super::support::{node, rust, World, C1, C2};

#[test]
#[ignore = "differential against the retired JS engine; set CHECKPOINT_JS_ORACLE and run with --ignored"]
fn numeric_boundary_and_refusal_order_match_node() {
    let world = World::new("numbers");
    for (budget, context) in [
        ("1.5", "3"),
        ("1e100", "1e20"),
        ("0", "3"),
        ("NaN", "3"),
        ("1000", "1.5"),
    ] {
        let args = [
            "diff",
            C1,
            C2,
            "--json",
            "--budget",
            budget,
            "--context",
            context,
        ];
        let mine = rust(&world, &args);
        let frozen = node(&world, &args);
        assert_eq!(
            (mine.code, &mine.stdout, &mine.stderr),
            (frozen.code, &frozen.stdout, &frozen.stderr),
            "budget={budget} context={context}"
        );
    }
}
