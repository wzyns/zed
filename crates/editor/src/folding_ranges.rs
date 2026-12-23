use language::{Point, language_settings::LanguageSettings};
use multi_buffer::AnchorRangeExt;
use project::lsp_store::LspFoldingRange;
use text::BufferId;
use ui::{Context, Window};

use crate::{DisplayMap, Editor, LSP_REQUEST_DEBOUNCE_TIMEOUT, LspDataKind};

impl Editor {
    pub(super) fn refresh_folding_ranges(
        &mut self,
        for_buffer: Option<BufferId>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if !self.lsp_data_enabled() || !self.use_document_folding_ranges {
            return;
        }
        let Some(project) = self.project.as_ref().map(|p| p.downgrade()) else {
            return;
        };

        let buffers_to_query = self
            .lsp_data_buffers(for_buffer, cx)
            .into_iter()
            .filter(|buffer| {
                let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
                settings.document_folding_ranges.enabled()
                    || (self.pending_auto_fold_imports && settings.auto_fold_imports)
            })
            .collect();
        self.spawn_lsp_data_tasks(
            LspDataKind::FoldingRanges,
            for_buffer,
            buffers_to_query,
            cx,
            |buffer, cx| {
                let project = project.clone();
                let buffer_id = buffer.read(cx).remote_id();
                cx.spawn_in(window, async move |editor, cx| {
                    cx.background_executor()
                        .timer(LSP_REQUEST_DEBOUNCE_TIMEOUT)
                        .await;

                    let Ok(task) = project.update(cx, |project, cx| {
                        project.lsp_store().update(cx, |lsp_store, cx| {
                            lsp_store.fetch_folding_ranges(&buffer, cx)
                        })
                    }) else {
                        return;
                    };
                    let ranges = task.await;

                    editor
                        .update_in(cx, |editor, window, cx| {
                            let settings = LanguageSettings::for_buffer(buffer.read(cx), cx);
                            if let Some(ranges) = &ranges
                                && editor.pending_auto_fold_imports
                                && settings.auto_fold_imports
                            {
                                // JDT LS may answer before the Java syntax tree is ready.
                                if ranges.iter().any(|range| range.is_imports)
                                    || !buffer.read(cx).language().is_some_and(|language| {
                                        language.name().as_ref() == "Java"
                                            && language.grammar().is_some()
                                    })
                                {
                                    editor.pending_auto_fold_imports = false;
                                    editor.fold_imports(ranges, window, cx);
                                }
                            }
                            if settings.document_folding_ranges.enabled() {
                                editor.display_map.update(cx, |display_map, cx| {
                                    display_map.set_lsp_folding_ranges(
                                        buffer_id,
                                        ranges.unwrap_or_default(),
                                        cx,
                                    );
                                });
                                cx.notify();
                            }
                        })
                        .ok();
                })
            },
        );
    }

    pub(super) fn try_fold_java_imports(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.pending_auto_fold_imports {
            return;
        }
        let Some(buffer) = self.buffer.read(cx).as_singleton() else {
            return;
        };
        let buffer = buffer.read(cx);
        if !buffer
            .language()
            .is_some_and(|language| language.name().as_ref() == "Java")
            || !LanguageSettings::for_buffer(buffer, cx).auto_fold_imports
        {
            return;
        }
        let snapshot = buffer.snapshot();
        let Some(layer) = snapshot.syntax_layers().next() else {
            return;
        };
        let root = layer.node();
        if root.kind() != "program" {
            return;
        }

        self.pending_auto_fold_imports = false;
        let mut cursor = root.walk();
        let mut imports = root
            .named_children(&mut cursor)
            .filter(|node| node.kind() == "import_declaration");
        let Some(first) = imports.next() else { return };
        let Some(last) = imports.last() else { return };
        let range = LspFoldingRange {
            range: snapshot.anchor_after(first.end_byte())..snapshot.anchor_before(last.end_byte()),
            collapsed_text: None,
            is_imports: true,
        };
        self.fold_imports(&[range], window, cx);
    }

    fn fold_imports(
        &mut self,
        ranges: &[LspFoldingRange],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !ranges.iter().any(|range| range.is_imports) {
            return;
        }
        let snapshot = self.display_snapshot(cx);
        let buffer = snapshot.buffer_snapshot();
        let selections = self.selections.all::<Point>(&snapshot);
        let mut imports = ranges
            .iter()
            .filter(|range| range.is_imports)
            .filter_map(|range| {
                DisplayMap::lsp_folding_crease(range.clone(), buffer, &snapshot.fold_placeholder)
            })
            .filter(|crease| {
                let range = crease.range().to_point(buffer);
                range.start.row < range.end.row
                    && !selections
                        .iter()
                        .any(|selection| selection.start < range.end && selection.end > range.start)
            })
            .collect::<Vec<_>>();
        imports.dedup_by(|a, b| a.range() == b.range());
        self.fold_creases(imports, false, window, cx);
    }

    pub fn document_folding_ranges_enabled(&self, cx: &ui::App) -> bool {
        self.use_document_folding_ranges && self.display_map.read(cx).has_lsp_folding_ranges()
    }

    /// Removes LSP folding creases for buffers whose `lsp_folding_ranges`
    /// setting has been turned off, and triggers a refresh so newly-enabled
    /// buffers get their ranges fetched.
    pub(super) fn clear_disabled_lsp_folding_ranges(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.use_document_folding_ranges {
            return;
        }

        let buffers_to_clear = self
            .buffer
            .read(cx)
            .all_buffers()
            .into_iter()
            .filter(|buffer| {
                let buffer = buffer.read(cx);
                !LanguageSettings::for_buffer(&buffer, cx)
                    .document_folding_ranges
                    .enabled()
            })
            .map(|buffer| buffer.read(cx).remote_id())
            .collect::<Vec<_>>();

        if !buffers_to_clear.is_empty() {
            self.display_map.update(cx, |display_map, cx| {
                for buffer_id in buffers_to_clear {
                    display_map.clear_lsp_folding_ranges(buffer_id, cx);
                }
            });
            cx.notify();
        }

        self.refresh_folding_ranges(None, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use futures::{FutureExt as _, StreamExt as _, channel::oneshot};
    use gpui::TestAppContext;
    use lsp::FoldingRange;
    use multi_buffer::MultiBufferRow;
    use pretty_assertions::assert_eq;
    use settings::DocumentFoldingRanges;

    use crate::{
        LSP_REQUEST_DEBOUNCE_TIMEOUT,
        editor_tests::{init_test, update_test_language_settings},
        test::editor_lsp_test_context::EditorLspTestContext,
    };

    async fn java_editor(cx: &mut TestAppContext) -> EditorLspTestContext {
        let java = language::Language::new(
            language::LanguageConfig {
                name: "Java".into(),
                matcher: language::LanguageMatcher {
                    path_suffixes: vec!["java".into()],
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            },
            None,
        );
        EditorLspTestContext::new(
            java,
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..Default::default()
            },
            cx,
        )
        .await
    }

    fn imports(start_line: u32, end_line: u32) -> FoldingRange {
        FoldingRange {
            start_line,
            start_character: None,
            end_line,
            end_character: None,
            kind: Some(lsp::FoldingRangeKind::Imports),
            collapsed_text: None,
        }
    }

    #[gpui::test]
    async fn test_auto_fold_imports_by_default_without_lsp_folding(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        let mut cx = java_editor(cx).await;
        let mut requests =
            cx.set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(|_, _, _| async {
                Ok(Some(vec![
                    imports(0, 1),
                    imports(2, 2),
                    imports(3, 4),
                    FoldingRange {
                        kind: None,
                        ..imports(5, 6)
                    },
                    FoldingRange {
                        kind: Some(lsp::FoldingRangeKind::Comment),
                        ..imports(7, 8)
                    },
                ]))
            });
        let text = "import a.A;\nimport b.B;\nimport c.C;\nimport d.D;\nimport ˇe.E;\nclass C {\n}\n/* abc\n */";
        cx.set_state(text);
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        cx.assert_editor_state(text);
        assert_eq!(
            cx.display_text(),
            "import a.A;⋯\nimport c.C;\nimport d.D;\nimport e.E;\nclass C {\n}\n/* abc\n */"
        );
        cx.update_editor(|editor, _, cx| {
            assert!(!editor.document_folding_ranges_enabled(cx));
        });
    }

    #[gpui::test]
    async fn test_auto_fold_imports_once(cx: &mut TestAppContext) {
        init_test(cx, |settings| {
            settings.defaults.auto_fold_imports = Some(true);
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });
        let mut cx = java_editor(cx).await;
        let mut requests =
            cx.set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(|_, _, _| async {
                Ok(Some(vec![imports(0, 1)]))
            });
        cx.set_state("ˇimport a.A;\nimport b.B;\nclass C {}");
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        assert_eq!(cx.display_text(), "import a.A;⋯\nclass C {}");
        cx.update_editor(|editor, window, cx| {
            editor.unfold_at(MultiBufferRow(0), window, cx);
        });
        cx.set_state("ˇimport a.A;\nimport b.B;\nclass D {}");
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        assert_eq!(cx.display_text(), "import a.A;\nimport b.B;\nclass D {}");
    }

    #[gpui::test]
    async fn test_auto_fold_imports_respects_language_override(cx: &mut TestAppContext) {
        init_test(cx, |settings| {
            settings.defaults.auto_fold_imports = Some(true);
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
            settings
                .languages
                .0
                .entry("Java".into())
                .or_default()
                .auto_fold_imports = Some(false);
        });
        let mut cx = java_editor(cx).await;
        let mut requests =
            cx.set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(|_, _, _| async {
                Ok(Some(vec![imports(0, 1)]))
            });
        cx.set_state("ˇimport a.A;\nimport b.B;");
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        assert_eq!(cx.display_text(), "import a.A;\nimport b.B;");
    }

    #[gpui::test]
    async fn test_auto_fold_imports_preserves_existing_folds(cx: &mut TestAppContext) {
        init_test(cx, |settings| {
            settings.defaults.auto_fold_imports = Some(true);
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });
        let mut cx = java_editor(cx).await;
        let mut requests =
            cx.set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(|_, _, _| async {
                Ok(Some(vec![imports(0, 1)]))
            });
        cx.set_state("ˇimport a.A;\nimport b.B;\nclass C {\n}");
        cx.update_editor(|editor, window, cx| {
            editor.fold_ranges(
                vec![language::Point::new(2, 9)..language::Point::new(3, 1)],
                false,
                window,
                cx,
            );
        });
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        assert_eq!(cx.display_text(), "import a.A;\nimport b.B;\nclass C {⋯");
    }

    #[gpui::test]
    async fn test_auto_fold_imports_only_on_initial_response(cx: &mut TestAppContext) {
        init_test(cx, |settings| {
            settings.defaults.auto_fold_imports = Some(true);
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });
        let mut cx = java_editor(cx).await;
        let mut requests =
            cx.set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(|_, _, _| async {
                Ok(Some(vec![]))
            });
        cx.set_state("ˇclass C {}");
        assert!(requests.next().await.is_some());
        cx.run_until_parked();

        let mut requests =
            cx.set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(|_, _, _| async {
                Ok(Some(vec![imports(0, 1)]))
            });
        cx.set_state("ˇimport a.A;\nimport b.B;\nclass C {}");
        assert!(requests.next().await.is_some());
        cx.run_until_parked();
        assert_eq!(cx.display_text(), "import a.A;\nimport b.B;\nclass C {}");
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_populates_creases(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![
                        FoldingRange {
                            start_line: 0,
                            start_character: Some(10),
                            end_line: 4,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 1,
                            start_character: Some(13),
                            end_line: 3,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 6,
                            start_character: Some(11),
                            end_line: 8,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: None,
                        },
                    ]))
                },
            );

        cx.set_state(
            "ˇfn main() {\n    if true {\n        println!(\"hello\");\n    }\n}\n\nfn other() {\n    let x = 1;\n}\n",
        );
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                editor.document_folding_ranges_enabled(cx),
                "Expected LSP folding ranges to be populated"
            );
        });

        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(
                !snapshot.is_line_folded(MultiBufferRow(0)),
                "Line 0 should not be folded before any fold action"
            );
            assert!(
                !snapshot.is_line_folded(MultiBufferRow(6)),
                "Line 6 should not be folded before any fold action"
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });

        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(
                snapshot.is_line_folded(MultiBufferRow(0)),
                "Line 0 should be folded after fold_at on an LSP crease"
            );
            assert_eq!(
                editor.display_text(cx),
                "fn main() ⋯\n\nfn other() {\n    let x = 1;\n}\n",
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(6), window, cx);
        });

        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(
                snapshot.is_line_folded(MultiBufferRow(6)),
                "Line 6 should be folded after fold_at on the second LSP crease"
            );
            assert_eq!(editor.display_text(cx), "fn main() ⋯\n\nfn other() ⋯\n",);
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_disabled_by_default(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        cx.set_state("ˇfn main() {\n    let x = 1;\n}\n");
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                !editor.document_folding_ranges_enabled(cx),
                "LSP folding ranges should not be enabled by default"
            );
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_toggling_off_removes_creases(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![FoldingRange {
                        start_line: 0,
                        start_character: Some(10),
                        end_line: 4,
                        end_character: Some(1),
                        kind: None,
                        collapsed_text: None,
                    }]))
                },
            );

        cx.set_state("ˇfn main() {\n    if true {\n        println!(\"hello\");\n    }\n}\n");
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                editor.document_folding_ranges_enabled(cx),
                "Expected LSP folding ranges to be active before toggling off"
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(
                snapshot.is_line_folded(MultiBufferRow(0)),
                "Line 0 should be folded via LSP crease before toggling off"
            );
            assert_eq!(editor.display_text(cx), "fn main() ⋯\n",);
        });

        update_test_language_settings(&mut cx.cx.cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::Off);
        });
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                !editor.document_folding_ranges_enabled(cx),
                "LSP folding ranges should be cleared after toggling off"
            );
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_toggling_off_drops_pending_response(cx: &mut TestAppContext) {
        init_test(cx, |_| {});
        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });
        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;
        let (response_sender, response_receiver) = oneshot::channel::<()>();
        let response_receiver = response_receiver.shared();
        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(move |_, _, _| {
                let response_receiver = response_receiver.clone();
                async move {
                    response_receiver.await.ok();
                    Ok(Some(vec![FoldingRange {
                        start_line: 0,
                        start_character: Some(10),
                        end_line: 2,
                        end_character: Some(1),
                        kind: None,
                        collapsed_text: None,
                    }]))
                }
            });

        cx.set_state("ˇfn main() {\n    println!(\"hello\");\n}\n");
        cx.executor()
            .advance_clock(LSP_REQUEST_DEBOUNCE_TIMEOUT * 2);
        cx.run_until_parked();
        update_test_language_settings(&mut cx.cx.cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::Off);
        });
        cx.run_until_parked();
        response_sender.send(()).unwrap();
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(!editor.document_folding_ranges_enabled(cx));
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_nested_folds(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![
                        FoldingRange {
                            start_line: 0,
                            start_character: Some(10),
                            end_line: 7,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 1,
                            start_character: Some(12),
                            end_line: 3,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 4,
                            start_character: Some(13),
                            end_line: 6,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: None,
                        },
                    ]))
                },
            );

        cx.set_state(
            "ˇfn main() {\n    if true {\n        a();\n    }\n    if false {\n        b();\n    }\n}\n",
        );
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(1), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(snapshot.is_line_folded(MultiBufferRow(1)));
            assert!(!snapshot.is_line_folded(MultiBufferRow(0)));
            assert_eq!(
                editor.display_text(cx),
                "fn main() {\n    if true ⋯\n    if false {\n        b();\n    }\n}\n",
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(4), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(snapshot.is_line_folded(MultiBufferRow(4)));
            assert_eq!(
                editor.display_text(cx),
                "fn main() {\n    if true ⋯\n    if false ⋯\n}\n",
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(snapshot.is_line_folded(MultiBufferRow(0)));
            assert_eq!(editor.display_text(cx), "fn main() ⋯\n",);
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_unsorted_from_server(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![
                        FoldingRange {
                            start_line: 6,
                            start_character: Some(11),
                            end_line: 8,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 0,
                            start_character: Some(10),
                            end_line: 4,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 1,
                            start_character: Some(13),
                            end_line: 3,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: None,
                        },
                    ]))
                },
            );

        cx.set_state(
            "ˇfn main() {\n    if true {\n        println!(\"hello\");\n    }\n}\n\nfn other() {\n    let x = 1;\n}\n",
        );
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                editor.document_folding_ranges_enabled(cx),
                "Expected LSP folding ranges to be populated despite unsorted server response"
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                "fn main() ⋯\n\nfn other() {\n    let x = 1;\n}\n",
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(6), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(editor.display_text(cx), "fn main() ⋯\n\nfn other() ⋯\n",);
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_switch_between_treesitter_and_lsp(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        let source =
            "fn main() {\n    let a = 1;\n    let b = 2;\n    let c = 3;\n    let d = 4;\n}\n";
        cx.set_state(&format!("ˇ{source}"));
        cx.run_until_parked();

        // Phase 1: tree-sitter / indentation-based folding (LSP folding OFF by default).
        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                !editor.document_folding_ranges_enabled(cx),
                "LSP folding ranges should be off by default"
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(
                snapshot.is_line_folded(MultiBufferRow(0)),
                "Indentation-based fold should work on the function"
            );
            assert_eq!(editor.display_text(cx), "fn main() {⋯}\n",);
        });

        cx.update_editor(|editor, window, cx| {
            editor.unfold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert!(
                !editor
                    .display_snapshot(cx)
                    .is_line_folded(MultiBufferRow(0)),
                "Function should be unfolded"
            );
        });

        // Phase 2: switch to LSP folding with non-syntactic ("odd") ranges.
        // The LSP returns two ranges that each cover a pair of let-bindings,
        // which is not something tree-sitter / indentation folding would produce.
        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![
                        FoldingRange {
                            start_line: 1,
                            start_character: Some(14),
                            end_line: 2,
                            end_character: Some(14),
                            kind: None,
                            collapsed_text: None,
                        },
                        FoldingRange {
                            start_line: 3,
                            start_character: Some(14),
                            end_line: 4,
                            end_character: Some(14),
                            kind: None,
                            collapsed_text: None,
                        },
                    ]))
                },
            );

        update_test_language_settings(&mut cx.cx.cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                editor.document_folding_ranges_enabled(cx),
                "LSP folding ranges should now be active"
            );
        });

        // The indentation fold at row 0 should no longer be available;
        // only the LSP ranges exist.
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert!(
                !editor
                    .display_snapshot(cx)
                    .is_line_folded(MultiBufferRow(0)),
                "Row 0 has no LSP crease, so fold_at should be a no-op"
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(1), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert!(
                editor
                    .display_snapshot(cx)
                    .is_line_folded(MultiBufferRow(1)),
                "First odd LSP range should fold"
            );
            assert_eq!(
                editor.display_text(cx),
                "fn main() {\n    let a = 1;⋯\n    let c = 3;\n    let d = 4;\n}\n",
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(3), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert!(
                editor
                    .display_snapshot(cx)
                    .is_line_folded(MultiBufferRow(3)),
                "Second odd LSP range should fold"
            );
            assert_eq!(
                editor.display_text(cx),
                "fn main() {\n    let a = 1;⋯\n    let c = 3;⋯\n}\n",
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.unfold_at(MultiBufferRow(1), window, cx);
            editor.unfold_at(MultiBufferRow(3), window, cx);
        });

        // Phase 3: switch back to tree-sitter by disabling LSP folding ranges.
        update_test_language_settings(&mut cx.cx.cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::Off);
        });
        cx.run_until_parked();

        cx.editor.read_with(&cx.cx.cx, |editor, cx| {
            assert!(
                !editor.document_folding_ranges_enabled(cx),
                "LSP folding ranges should be cleared after switching back"
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            let snapshot = editor.display_snapshot(cx);
            assert!(
                snapshot.is_line_folded(MultiBufferRow(0)),
                "Indentation-based fold should work again after switching back"
            );
            assert_eq!(editor.display_text(cx), "fn main() {⋯}\n",);
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_collapsed_text(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![
                        // main: custom collapsed text
                        FoldingRange {
                            start_line: 0,
                            start_character: Some(10),
                            end_line: 4,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: Some("{ fn body }".to_string()),
                        },
                        // other: collapsed text longer than the original folded content
                        FoldingRange {
                            start_line: 6,
                            start_character: Some(11),
                            end_line: 8,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: Some("{ this collapsed text is intentionally much longer than the original function body it replaces }".to_string()),
                        },
                        // emoji: collapsed text WITH emoji and multi-byte chars
                        FoldingRange {
                            start_line: 10,
                            start_character: Some(11),
                            end_line: 13,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: Some("{ 🦀…café }".to_string()),
                        },
                        // outer: collapsed text on the outer fn
                        FoldingRange {
                            start_line: 15,
                            start_character: Some(11),
                            end_line: 22,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: Some("{ outer… }".to_string()),
                        },
                        // inner_a: nested inside outer, with collapsed text
                        FoldingRange {
                            start_line: 16,
                            start_character: Some(17),
                            end_line: 18,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: Some("{ a }".to_string()),
                        },
                        // inner_b: nested inside outer, no collapsed text
                        FoldingRange {
                            start_line: 19,
                            start_character: Some(17),
                            end_line: 21,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: None,
                        },
                        // newline: collapsed text containing \n
                        FoldingRange {
                            start_line: 24,
                            start_character: Some(13),
                            end_line: 27,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: Some("{\n  …\n}".to_string()),
                        },
                    ]))
                },
            );

        cx.set_state(
            &[
                "ˇfn main() {\n",
                "    if true {\n",
                "        println!(\"hello\");\n",
                "    }\n",
                "}\n",
                "\n",
                "fn other() {\n",
                "    let x = 1;\n",
                "}\n",
                "\n",
                "fn emoji() {\n",
                "    let a = \"🦀🔥\";\n",
                "    let b = \"café\";\n",
                "}\n",
                "\n",
                "fn outer() {\n",
                "    fn inner_a() {\n",
                "        let x = 1;\n",
                "    }\n",
                "    fn inner_b() {\n",
                "        let y = 2;\n",
                "    }\n",
                "}\n",
                "\n",
                "fn newline() {\n",
                "    let a = 1;\n",
                "    let b = 2;\n",
                "}\n",
            ]
            .concat(),
        );
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        let unfolded_text = [
            "fn main() {\n",
            "    if true {\n",
            "        println!(\"hello\");\n",
            "    }\n",
            "}\n",
            "\n",
            "fn other() {\n",
            "    let x = 1;\n",
            "}\n",
            "\n",
            "fn emoji() {\n",
            "    let a = \"🦀🔥\";\n",
            "    let b = \"café\";\n",
            "}\n",
            "\n",
            "fn outer() {\n",
            "    fn inner_a() {\n",
            "        let x = 1;\n",
            "    }\n",
            "    fn inner_b() {\n",
            "        let y = 2;\n",
            "    }\n",
            "}\n",
            "\n",
            "fn newline() {\n",
            "    let a = 1;\n",
            "    let b = 2;\n",
            "}\n",
        ]
        .concat();

        // Fold newline fn — collapsed text that itself contains \n
        // (newlines are sanitized to spaces to keep folds single-line).
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(24), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() {\n",
                    "    if true {\n",
                    "        println!(\"hello\");\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn other() {\n",
                    "    let x = 1;\n",
                    "}\n",
                    "\n",
                    "fn emoji() {\n",
                    "    let a = \"🦀🔥\";\n",
                    "    let b = \"café\";\n",
                    "}\n",
                    "\n",
                    "fn outer() {\n",
                    "    fn inner_a() {\n",
                    "        let x = 1;\n",
                    "    }\n",
                    "    fn inner_b() {\n",
                    "        let y = 2;\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn newline() { … }\n",
                ]
                .concat(),
            );
        });

        cx.update_editor(|editor, window, cx| {
            editor.unfold_all(&crate::actions::UnfoldAll, window, cx);
        });

        // Fold main — custom collapsed text.
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() { fn body }\n",
                    "\n",
                    "fn other() {\n",
                    "    let x = 1;\n",
                    "}\n",
                    "\n",
                    "fn emoji() {\n",
                    "    let a = \"🦀🔥\";\n",
                    "    let b = \"café\";\n",
                    "}\n",
                    "\n",
                    "fn outer() {\n",
                    "    fn inner_a() {\n",
                    "        let x = 1;\n",
                    "    }\n",
                    "    fn inner_b() {\n",
                    "        let y = 2;\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn newline() {\n",
                    "    let a = 1;\n",
                    "    let b = 2;\n",
                    "}\n",
                ]
                .concat(),
            );
        });

        // Fold emoji fn — multi-byte / emoji collapsed text (main still folded).
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(10), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() { fn body }\n",
                    "\n",
                    "fn other() {\n",
                    "    let x = 1;\n",
                    "}\n",
                    "\n",
                    "fn emoji() { 🦀…café }\n",
                    "\n",
                    "fn outer() {\n",
                    "    fn inner_a() {\n",
                    "        let x = 1;\n",
                    "    }\n",
                    "    fn inner_b() {\n",
                    "        let y = 2;\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn newline() {\n",
                    "    let a = 1;\n",
                    "    let b = 2;\n",
                    "}\n",
                ]
                .concat(),
            );
        });

        // Fold a nested range (inner_a) while outer is still unfolded.
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(16), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() { fn body }\n",
                    "\n",
                    "fn other() {\n",
                    "    let x = 1;\n",
                    "}\n",
                    "\n",
                    "fn emoji() { 🦀…café }\n",
                    "\n",
                    "fn outer() {\n",
                    "    fn inner_a() { a }\n",
                    "    fn inner_b() {\n",
                    "        let y = 2;\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn newline() {\n",
                    "    let a = 1;\n",
                    "    let b = 2;\n",
                    "}\n",
                ]
                .concat(),
            );
        });

        // Unfold everything to reset.
        cx.update_editor(|editor, window, cx| {
            editor.unfold_all(&crate::actions::UnfoldAll, window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(editor.display_text(cx), unfolded_text);
        });

        // Fold ALL at once and verify every fold.
        cx.update_editor(|editor, window, cx| {
            editor.fold_all(&crate::actions::FoldAll, window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() { fn body }\n",
                    "\n",
                    "fn other() { this collapsed text is intentionally much longer than the original function body it replaces }\n",
                    "\n",
                    "fn emoji() { 🦀…café }\n",
                    "\n",
                    "fn outer() { outer… }\n",
                    "\n",
                    "fn newline() { … }\n",
                ]
                .concat(),
            );
        });

        // Unfold all again, then fold only the outer, which should swallow inner folds.
        cx.update_editor(|editor, window, cx| {
            editor.unfold_all(&crate::actions::UnfoldAll, window, cx);
        });
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(15), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() {\n",
                    "    if true {\n",
                    "        println!(\"hello\");\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn other() {\n",
                    "    let x = 1;\n",
                    "}\n",
                    "\n",
                    "fn emoji() {\n",
                    "    let a = \"🦀🔥\";\n",
                    "    let b = \"café\";\n",
                    "}\n",
                    "\n",
                    "fn outer() { outer… }\n",
                    "\n",
                    "fn newline() {\n",
                    "    let a = 1;\n",
                    "    let b = 2;\n",
                    "}\n",
                ]
                .concat(),
            );
        });

        // Unfold the outer, then fold both inners independently.
        cx.update_editor(|editor, window, cx| {
            editor.unfold_all(&crate::actions::UnfoldAll, window, cx);
        });
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(16), window, cx);
            editor.fold_at(MultiBufferRow(19), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn main() {\n",
                    "    if true {\n",
                    "        println!(\"hello\");\n",
                    "    }\n",
                    "}\n",
                    "\n",
                    "fn other() {\n",
                    "    let x = 1;\n",
                    "}\n",
                    "\n",
                    "fn emoji() {\n",
                    "    let a = \"🦀🔥\";\n",
                    "    let b = \"café\";\n",
                    "}\n",
                    "\n",
                    "fn outer() {\n",
                    "    fn inner_a() { a }\n",
                    "    fn inner_b() ⋯\n",
                    "}\n",
                    "\n",
                    "fn newline() {\n",
                    "    let a = 1;\n",
                    "    let b = 2;\n",
                    "}\n",
                ]
                .concat(),
            );
        });
    }

    #[gpui::test]
    async fn test_lsp_folding_ranges_with_multibyte_characters(cx: &mut TestAppContext) {
        init_test(cx, |_| {});

        update_test_language_settings(cx, &|settings| {
            settings.defaults.document_folding_ranges = Some(DocumentFoldingRanges::On);
        });

        let mut cx = EditorLspTestContext::new_rust(
            lsp::ServerCapabilities {
                folding_range_provider: Some(lsp::FoldingRangeProviderCapability::Simple(true)),
                ..lsp::ServerCapabilities::default()
            },
            cx,
        )
        .await;

        // √ is 3 bytes in UTF-8 but 1 code unit in UTF-16.
        // LSP character offsets are UTF-16, so interpreting them as byte
        // offsets lands inside a multi-byte character and panics.
        let mut folding_request = cx
            .set_request_handler::<lsp::request::FoldingRangeRequest, _, _>(
                move |_, _, _| async move {
                    Ok(Some(vec![
                        // Outer fold: start/end on ASCII-only lines (sanity check).
                        FoldingRange {
                            start_line: 0,
                            start_character: Some(16),
                            end_line: 8,
                            end_character: Some(1),
                            kind: None,
                            collapsed_text: None,
                        },
                        // Inner fold whose start_character falls among multi-byte chars.
                        // Line 1 is "    //√√√√√√√√√√"
                        //   UTF-16 offsets: 0-3=' ', 4='/', 5='/', 6-15='√'×10
                        //   Byte offsets:   0-3=' ', 4='/', 5='/', 6..35='√'×10 (3 bytes each)
                        // start_character=8 (UTF-16) → after "    //√√", byte offset would be 12
                        //   but naively using 8 as byte offset hits inside the first '√'.
                        FoldingRange {
                            start_line: 1,
                            start_character: Some(8),
                            end_line: 3,
                            end_character: Some(5),
                            kind: None,
                            collapsed_text: None,
                        },
                    ]))
                },
            );

        // Line 0: "fn multibyte() {"       (16 UTF-16 units)
        // Line 1: "    //√√√√√√√√√√"       (16 UTF-16 units, 36 bytes)
        // Line 2: "    let y = 2;"          (14 UTF-16 units)
        // Line 3: "    //√√√|end"           (13 UTF-16 units; '|' is just a visual marker)
        // Line 4: "    if true {"           (14 UTF-16 units)
        // Line 5: "        let a = \"√√\";" (22 UTF-16 units, 28 bytes)
        // Line 6: "    }"                   (5 UTF-16 units)
        // Line 7: "    let z = 3;"          (14 UTF-16 units)
        // Line 8: "}"                       (1 UTF-16 unit)
        cx.set_state(
            &[
                "ˇfn multibyte() {\n",
                "    //√√√√√√√√√√\n",
                "    let y = 2;\n",
                "    //√√√|end\n",
                "    if true {\n",
                "        let a = \"√√\";\n",
                "    }\n",
                "    let z = 3;\n",
                "}\n",
            ]
            .concat(),
        );
        assert!(folding_request.next().await.is_some());
        cx.run_until_parked();

        // Fold the inner range whose start_character lands among √ chars.
        // Fold spans from line 1 char 8 ("    //√√" visible) to line 3 char 5
        // ("/√√√|end" visible after fold marker).
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(1), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(
                editor.display_text(cx),
                [
                    "fn multibyte() {\n",
                    "    //√√⋯/√√√|end\n",
                    "    if true {\n",
                    "        let a = \"√√\";\n",
                    "    }\n",
                    "    let z = 3;\n",
                    "}\n",
                ]
                .concat(),
            );
        });

        // Unfold, then fold the outer range to make sure it works too.
        cx.update_editor(|editor, window, cx| {
            editor.unfold_all(&crate::actions::UnfoldAll, window, cx);
        });
        cx.update_editor(|editor, window, cx| {
            editor.fold_at(MultiBufferRow(0), window, cx);
        });
        cx.update_editor(|editor, _window, cx| {
            assert_eq!(editor.display_text(cx), "fn multibyte() {⋯\n",);
        });
    }
}
