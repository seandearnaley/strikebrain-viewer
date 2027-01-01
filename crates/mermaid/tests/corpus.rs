use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use strikebrain_mermaid::{
    Appearance, CancelToken, DiagramError, DiagramTheme, MermaidRenderer, RenderOptions, TextFont,
    TextMetrics,
};

struct CorpusCase {
    id: &'static str,
    expected_family: &'static str,
    source: &'static str,
}

const GOLDEN_CORPUS: &[CorpusCase] = &[
    CorpusCase {
        id: "flowchart_architecture",
        expected_family: "flowchart",
        source: r"flowchart TB
    Client[Desktop Client] --> API[API Gateway]
    subgraph Core[Core Services]
        API --> Auth{Auth Valid?}
        Auth -->|Yes| Worker[Index Worker]
        Auth -->|No| Reject([401 Unauthorized])
        Worker --> DB[(SQLite Index)]
    end",
    },
    CorpusCase {
        id: "flowchart_lr_br_labels",
        expected_family: "flowchart",
        source: r"flowchart LR
    A[Markdown File<br/>UTF-8 Input] --> B[Merman Parser<br/>34 Families]
    B --> C[Layout Engine<br/>Dagre / Shoal]
    C --> D[GPUI Retina<br/>SVG Surface]",
    },
    CorpusCase {
        id: "sequence_auth_flow",
        expected_family: "sequence",
        source: r#"sequenceDiagram
    autonumber
    actor User
    participant App as Strikebrain Viewer
    participant Index as Local Index
    User->>App: Search "sunset"
    activate App
    App->>Index: Hybrid FTS + Vector Query
    activate Index
    alt Index Ready
        Index-->>App: Ranked Matches
    else Building Index
        Index-->>App: Partial FTS Matches
    end
    deactivate Index
    Note over User,App: Instant non-blocking results
    App-->>User: Render Gallery
    deactivate App"#,
    },
    CorpusCase {
        id: "state_lifecycle",
        expected_family: "state",
        source: r"stateDiagram-v2
    [*] --> Idle
    Idle --> Checking: Launch / Manual Check
    Checking --> Idle: Up to date
    Checking --> Downloading: Newer version
    state Downloading {
        [*] --> Streaming
        Streaming --> Verifying: SHA-256 Match
    }
    Downloading --> Ready: Signature Valid
    Ready --> [*]: Restart to Update",
    },
    CorpusCase {
        id: "class_domain_model",
        expected_family: "class",
        source: r"classDiagram
    class MermaidRenderer {
        +DiagramTheme theme
        +render(source, options, cancel) RenderedDiagram
    }
    class DiagramPalette {
        +String canvas
        +String accent
        +strikebrain_light() DiagramPalette
        +strikebrain_dark() DiagramPalette
    }
    class TextMetrics {
        <<interface>>
        +measure_width(text, font) f32
    }
    MermaidRenderer *-- DiagramPalette
    MermaidRenderer o-- TextMetrics",
    },
    CorpusCase {
        id: "er_schema",
        expected_family: "er",
        source: r"erDiagram
    FOLDER ||--o{ FILE : contains
    FILE ||--o| EMBEDDING : indexed_as
    FILE ||--o{ SMART_VIEW_ITEM : matches
    SMART_VIEW ||--o{ SMART_VIEW_ITEM : collects
    FOLDER {
        string path PK
        int file_count
    }
    FILE {
        string path PK
        int size_bytes
        string kind
    }
    EMBEDDING {
        string path FK
        blob vector
    }",
    },
    CorpusCase {
        id: "pie_breakdown",
        expected_family: "pie",
        source: r#"pie showData
    title Workspace Storage by Kind
    "Images" : 48
    "Video" : 31
    "Audio" : 12
    "Text & Code" : 9"#,
    },
    CorpusCase {
        id: "gantt_roadmap",
        expected_family: "gantt",
        source: r"gantt
    title Native Mermaid Rollout
    dateFormat YYYY-MM-DD
    section Core Engine
    Reusable crate and Theme v2 :done, core, 2026-12-26, 2d
    Official Mermaid parity check :active, parity, after core, 1d
    section Viewer UI
    Inline Markdown blocks :md, after parity, 2d
    Standalone mmd files :mmd, after md, 1d",
    },
    CorpusCase {
        id: "timeline_history",
        expected_family: "timeline",
        source: r"timeline
    title Strikebrain Milestones
    v0.11 : Semantic Move : Side-by-Side Compare : Rich Inspector
    v0.12 : HEIC & RAW : CSV Tables : Out-of-Process PDF
    v0.13 : Streaming Video : Follow Folder : Single-File Window
    v0.14 : In-App Release Notes",
    },
    CorpusCase {
        id: "mindmap_topics",
        expected_family: "mindmap",
        source: r"mindmap
  root((Strikebrain))
    Browse
      Gallery
      List
      Quick View
    Understand
      Storage Treemap
      Semantic Atlas
      Rich Inspector
    Organize
      Move to
      Trash with Undo",
    },
    CorpusCase {
        id: "git_branching",
        expected_family: "gitGraph",
        source: r#"gitGraph
    commit id: "v0.13.0"
    branch str-183-notes
    checkout str-183-notes
    commit id: "Parse notes"
    commit id: "Add dialog"
    checkout main
    merge str-183-notes tag: "v0.14.0"
    branch str-185-mermaid
    commit id: "crates/mermaid""#,
    },
    CorpusCase {
        id: "xychart_metrics",
        expected_family: "xychart",
        source: r#"xychart-beta
    title "Index Throughput (files/sec)"
    x-axis [v0.8, v0.9, v0.10, v0.11, v0.12]
    y-axis "Files / sec" 0 --> 120
    bar [12, 28, 54, 88, 112]
    line [12, 28, 54, 88, 112]"#,
    },
    CorpusCase {
        id: "quadrant_matrix",
        expected_family: "quadrantChart",
        source: r"quadrantChart
    title Feature Priority Matrix
    x-axis Low Effort --> High Effort
    y-axis Low Impact --> High Impact
    quadrant-1 Plan Carefully
    quadrant-2 Ship First
    quadrant-3 Defer
    quadrant-4 Quick Polish
    Mermaid Diagrams: [0.35, 0.88]
    Release Notes: [0.22, 0.72]
    Video Streaming: [0.78, 0.91]",
    },
    CorpusCase {
        id: "kanban_board",
        expected_family: "kanban",
        source: r"kanban
  Todo
    id1[Standalone .mmd Stage View]
  In Progress
    id2[Reusable crates/mermaid engine]
  Done
    id3[In-app release notes v0.14.0]",
    },
];

struct CountingMetrics {
    calls: Arc<AtomicUsize>,
}

impl TextMetrics for CountingMetrics {
    fn measure_width(&self, text: &str, font: TextFont<'_>) -> Option<f32> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let chars = u16::try_from(text.chars().count()).unwrap_or(u16::MAX);
        Some(f32::from(chars) * font.size * 0.58)
    }
}

#[test]
fn golden_corpus_renders_in_app_native_and_official_themes() {
    let themes = [
        DiagramTheme::strikebrain(Appearance::Light),
        DiagramTheme::strikebrain(Appearance::Dark),
        DiagramTheme::Official(Appearance::Light),
        DiagramTheme::Official(Appearance::Dark),
    ];

    for theme in themes {
        let engine = MermaidRenderer::new(theme.clone()).unwrap();
        let cancel = CancelToken::new();
        for case in GOLDEN_CORPUS {
            let options = RenderOptions {
                diagram_id: Some(format!("corpus-{}", case.id)),
                ..RenderOptions::default()
            };
            let diagram = engine
                .render(case.source, &options, &cancel)
                .unwrap_or_else(|err| panic!("{} failed under {theme:?}: {err}", case.id));
            assert_eq!(
                diagram.family, case.expected_family,
                "family mismatch for {}",
                case.id
            );
            assert!(diagram.width > 0.0 && diagram.height > 0.0, "{}", case.id);
            assert!(diagram.svg.contains("<svg"), "{}", case.id);
            assert!(
                !diagram.svg.contains("<foreignObject"),
                "{} emitted foreignObject",
                case.id
            );
            assert!(
                !diagram.svg.contains("<script"),
                "{} emitted script",
                case.id
            );
        }
    }
}

#[test]
fn host_text_metrics_callback_is_invoked_during_layout() {
    let calls = Arc::new(AtomicUsize::new(0));
    let engine = MermaidRenderer::new(DiagramTheme::strikebrain(Appearance::Light))
        .unwrap()
        .with_text_metrics(Arc::new(CountingMetrics {
            calls: Arc::clone(&calls),
        }));
    let diagram = engine
        .render(
            "flowchart LR\n  Start[Measure Host Text] --> Finish[Exact Width]",
            &RenderOptions::default(),
            &CancelToken::new(),
        )
        .unwrap();
    assert!(diagram.width > 0.0);
    assert!(
        calls.load(Ordering::Relaxed) > 0,
        "expected host text metrics to be consulted during layout"
    );
}

#[test]
fn a_node_with_a_link_draws() {
    for theme in [
        DiagramTheme::strikebrain(Appearance::Light),
        DiagramTheme::Official(Appearance::Dark),
    ] {
        let engine = MermaidRenderer::new(theme).unwrap();
        let source = "flowchart LR\nA --> B\nclick A \"https://example.com\" _blank";
        let drawn = engine.render(source, &RenderOptions::default(), &CancelToken::new());
        assert!(drawn.unwrap().svg.contains("https://example.com"));
    }
}

#[test]
fn a_diagram_that_takes_too_long_is_not_one_that_was_cancelled() {
    let engine = MermaidRenderer::new(DiagramTheme::strikebrain(Appearance::Dark)).unwrap();
    let options = RenderOptions {
        timeout: Duration::ZERO,
        ..RenderOptions::default()
    };
    let drawn = engine.render("flowchart LR\nA --> B", &options, &CancelToken::new());
    let message = drawn.unwrap_err().to_string();
    assert_eq!(message, "Mermaid diagram took too long to draw");
}

#[test]
fn cancellation_and_invalid_syntax_fail_cleanly() {
    let engine = MermaidRenderer::new(DiagramTheme::strikebrain(Appearance::Dark)).unwrap();

    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert_eq!(
        engine.render(
            "flowchart LR\nA --> B",
            &RenderOptions::default(),
            &cancelled,
        ),
        Err(DiagramError::Cancelled)
    );

    let broken = engine.render(
        "not_a_real_diagram_type\n  foo --> bar",
        &RenderOptions::default(),
        &CancelToken::new(),
    );
    assert!(
        matches!(broken, Err(DiagramError::Syntax(_))),
        "expected Syntax error, got {broken:?}"
    );
}
