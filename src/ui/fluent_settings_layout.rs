//! Layout of the established NDR preferences dialog, in original page units.
//! The Fluent controls use
//! slightly larger metrics and scroll on small screens / long translations.
use super::*;

fn place(item: &mut Item, x: f32, y: f32, w: f32, h: f32, label: f32) {
    item.geometry = [x, y, w, h, label];
}
fn row(items: &mut [Item], key: &str, x: f32, y: f32, w: f32, h: f32, label: f32) {
    if let Some(i) = items.iter_mut().find(|i| i.key == key) {
        place(i, x, y, w, h, label);
    }
}
fn action(items: &mut [Item], a: SettingsAction, x: f32, y: f32, w: f32, h: f32) {
    if let Some(i) = items.iter_mut().find(|i| i.action == Some(a)) {
        place(i, x, y, w, h, 0.0);
    }
}
fn checks(items: &mut [Item], x: f32, w: f32, entries: &[(f32, &str)]) {
    for &(y, key) in entries {
        row(items, key, x, y, w, 19.0, 0.0);
    }
}
fn item_text(kind: i32, text: &str, x: f32, y: f32, w: f32, h: f32) -> Item {
    let mut item = Item::label(kind, text);
    place(&mut item, x, y, w, h, 0.0);
    item
}
pub(super) fn arrange(form: &SettingsForm, tab: usize, mut items: Vec<Item>) -> Vec<Item> {
    let cap = |key: &str, fallback: &str| {
        form.captions
            .get(key)
            .map_or_else(|| fallback.to_owned(), |s| caption(s))
    };
    // The original section/note rows on pages 0..7 become their actual
    // group frames and captions below. All interactive rows stay intact.
    if tab < 8 {
        items.retain(|i| i.kind >= 2);
    }
    let mut decorations = Vec::new();
    let mut group = |key: &str, fallback: &str, x: f32, y: f32, w: f32, h: f32| {
        decorations.push(item_text(7, &cap(key, fallback), x, y, w, h));
    };
    match tab {
        0 => {
            group("GroupBox.gbFont", "Font", 10., 7., 208., 94.);
            group("RadioGroup.rgCharCase", "Charcase", 10., 107., 208., 112.);
            group("GroupBox.gbFormat", "Format", 10., 225., 208., 199.);
            group("GroupBox.gbViewStyle", "File List", 224., 7., 322., 417.);
            row(&mut items, "ListFontSize", 20., 24., 188., 17., 72.);
            row(&mut items, "ListFont", 20., 43., 188., 17., 72.);
            for i in &mut items {
                if matches!(i.key.as_str(), "ListFont" | "ListFontSize") {
                    i.presentation = 4;
                }
            }
            action(
                &mut items,
                SettingsAction::ChooseFont(false),
                42.,
                63.,
                144.,
                25.,
            );
            row(&mut items, "CharacterCase", 16., 124., 196., 90., 0.);
            if let Some(i) = items.iter_mut().find(|i| i.key == "CharacterCase") {
                i.presentation = 1;
            }
            row(&mut items, "DateFormat", 20., 246., 188., 24., 77.);
            row(&mut items, "TimeFormat", 20., 294., 188., 24., 77.);
            row(&mut items, "SizeUnit", 20., 326., 188., 24., 77.);
            checks(
                &mut items,
                20.,
                188.,
                &[
                    (274., "UseDateAge"),
                    (355., "UseThousandsSeparator"),
                    (390., "AttachExtensionToName"),
                ],
            );
            checks(
                &mut items,
                235.,
                301.,
                &[
                    (27., "ShowIcons"),
                    (47., "ShowDriveList"),
                    (67., "ShowColumnLines"),
                    (87., "ShowRowLines"),
                    (107., "UseLogicalSort"),
                ],
            );
            row(&mut items, "ListLineSpace", 235., 127., 145., 29., 62.);
            row(&mut items, "ThumbnailSize", 391., 127., 145., 29., 62.);
            decorations.push(item_text(9, "", 234., 161., 302., 0.8));
            decorations.push(item_text(9, "", 384., 168., 0.7, 246.));
            for (side, n, x) in [("Left", "1", 235.), ("Right", "2", 391.)] {
                decorations.push(item_text(
                    10,
                    &cap(
                        if n == "1" {
                            "Caption.lListView1"
                        } else {
                            "Caption.lListView2"
                        },
                        if n == "1" { "Left Pane" } else { "Right Pane" },
                    ),
                    x,
                    165.,
                    145.,
                    20.,
                ));
                row(
                    &mut items,
                    &format!("{side}ViewStyle"),
                    x,
                    185.,
                    145.,
                    40.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}AlwaysShowFolderSize"),
                    x,
                    228.,
                    145.,
                    19.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}AutoFolderSize"),
                    x,
                    249.,
                    145.,
                    19.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}ScrollStep"),
                    x,
                    270.,
                    145.,
                    19.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}SortMode"),
                    x,
                    290.,
                    145.,
                    40.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}SortDescending"),
                    x,
                    331.,
                    145.,
                    19.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}ShowHiddenFiles"),
                    x,
                    351.,
                    145.,
                    19.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}ColumnCount"),
                    x,
                    373.,
                    145.,
                    40.,
                    0.,
                );
            }
        }
        1 => {
            checks(
                &mut items,
                32.,
                470.,
                &[
                    (24., "TreeWindowMatchesMainSize"),
                    (47., "SaveFolderTreeState"),
                    (70., "ShowHiddenFoldersInTree"),
                    (93., "ShowFolderTreeIcons"),
                ],
            );
            row(
                &mut items,
                "FolderTreeItemWidth",
                32.,
                133.,
                340.,
                28.,
                170.,
            );
            decorations.push(item_text(
                7,
                &cap("GroupBox.gbTreeFont", "Font"),
                32.,
                173.,
                260.,
                103.,
            ));
            row(&mut items, "FolderTreeFontSize", 44., 191., 236., 18., 85.);
            row(&mut items, "FolderTreeFont", 44., 211., 236., 18., 85.);
            for i in &mut items {
                if matches!(i.key.as_str(), "FolderTreeFont" | "FolderTreeFontSize") {
                    i.presentation = 4;
                }
            }
            action(
                &mut items,
                SettingsAction::ChooseFont(true),
                87.,
                237.,
                150.,
                25.,
            );
        }
        2 => {
            if let Some(i) = items.iter_mut().find(|i| i.kind == 8) {
                place(i, 12., 15., 172., 369., 0.);
            }
            if let Some(i) = items
                .iter_mut()
                .find(|i| i.target == Target::ColorSelection)
            {
                place(i, 193., 15., 265., 369., 0.);
                i.presentation = 2;
            }
            for (y, a) in [
                (36., SettingsAction::AddColor),
                (67., SettingsAction::EditColor),
                (98., SettingsAction::DeleteColor),
                (281., SettingsAction::ExportColors),
                (312., SettingsAction::ImportColors),
            ] {
                action(&mut items, a, 467., y, 81., 25.);
            }
            decorations.push(item_text(1, &form.color_captions[6], 12., 390., 175., 40.));
            row(
                &mut items,
                "UseNexusFileColorMap",
                193.,
                395.,
                355.,
                22.,
                0.,
            );
        }
        3 => {
            checks(
                &mut items,
                24.,
                505.,
                &[
                    (16., "SelectFolders"),
                    (38., "UseExplorerMenu"),
                    (60., "RemoveReadOnlyWhenCopying"),
                    (83., "SaveDriveFolders"),
                    (105., "ConfirmDragDrop"),
                    (128., "PlayCompletionSound"),
                    (151., "PlayWaveInProgram"),
                    (177., "UseTabs"),
                    (203., "ShowDeleteButton"),
                ],
            );
            row(&mut items, "DefaultDeleteButton", 46., 227., 345., 40., 0.);
            row(&mut items, "EscapeKeyAction", 24., 284., 345., 40., 0.);
        }
        4 => {
            group(
                "GroupBox.gbPrograms",
                "External Program",
                32.,
                24.,
                481.,
                101.,
            );
            row(&mut items, "TextViewerPath", 42., 47., 459., 25., 108.);
            row(&mut items, "TextEditorPath", 42., 83., 459., 25., 108.);
        }
        5 => {
            group("GroupBox.gbMyFolders", "Paths", 24., 16., 501., 209.);
            group(
                "GroupBox.gbStartPath",
                "Start Folder",
                24.,
                240.,
                501.,
                125.,
            );
            decorations.push(item_text(
                1,
                &cap(
                    "Caption.lHelpPath",
                    "Leave blank to use system default path",
                ),
                40.,
                40.,
                470.,
                23.,
            ));
            for (y, name) in [
                (69., "Documents"),
                (97., "Pictures"),
                (125., "Music"),
                (153., "Videos"),
                (181., "Downloads"),
            ] {
                row(
                    &mut items,
                    &format!("SpecialFolder:{name}"),
                    40.,
                    y,
                    472.,
                    25.,
                    111.,
                );
            }
            decorations.push(item_text(
                1,
                &cap(
                    "Caption.lHelpStartPath",
                    "Always start NDR with following folders",
                ),
                40.,
                262.,
                470.,
                23.,
            ));
            for (y, side) in [(290., "Left"), (328., "Right")] {
                row(
                    &mut items,
                    &format!("{side}StartPathEnabled"),
                    40.,
                    y,
                    192.,
                    25.,
                    0.,
                );
                row(
                    &mut items,
                    &format!("{side}StartPath"),
                    235.,
                    y,
                    277.,
                    25.,
                    0.,
                );
                if let Some(i) = items
                    .iter_mut()
                    .find(|i| i.key == format!("{side}StartPath"))
                {
                    i.presentation = 5;
                }
            }
        }
        6 => {
            if let Some(i) = items
                .iter_mut()
                .find(|i| i.target == Target::FunctionSelection)
            {
                place(i, 20., 18., 514., 373., 0.);
                i.presentation = 3;
            }
            decorations.push(item_text(
                1,
                &cap("Caption.TntLabel66", "^F1 = Ctrl + F1"),
                20.,
                399.,
                315.,
                25.,
            ));
            action(
                &mut items,
                SettingsAction::EditFunctionKey,
                368.,
                399.,
                79.,
                25.,
            );
            action(
                &mut items,
                SettingsAction::ResetFunctionKey,
                455.,
                399.,
                79.,
                25.,
            );
        }
        7 => {
            row(&mut items, "MaxRecentFileCount", 24., 18., 476., 27., 330.);
            row(&mut items, "ExplorerShortcutKey", 24., 51., 430., 25., 348.);
            decorations.push(item_text(
                1,
                &cap("Caption.lApplyAfterRestart", "(Restart required)"),
                24.,
                77.,
                500.,
                20.,
            ));
            checks(
                &mut items,
                24.,
                505.,
                &[
                    (100., "CheckForUpdatesOnStartup"),
                    (122., "UseDescriptionFile"),
                    (144., "UseSingleInstance"),
                    (166., "UseAlternateDriveHandling"),
                    (188., "HideWhenMinimized"),
                ],
            );
            decorations.push(item_text(
                7,
                &cap("GroupBox.gbAlpha", "Window Transparency"),
                24.,
                221.,
                315.,
                161.,
            ));
            row(&mut items, "UseWindowAlpha", 40., 249., 287., 20., 0.);
            row(&mut items, "WindowAlpha", 40., 276., 287., 50., 0.);
            row(&mut items, "UseMenuAlpha", 40., 340., 287., 20., 0.);
        }
        _ => {}
    }
    // Keep unexpected / future settings visible rather than silently dropping
    // them. The NDR extension tab keeps its traditional label/control rows.
    let mut next_y = if tab < 8 { 440. } else { 10. };
    for i in &mut items {
        if i.geometry[2] > 0. {
            continue;
        }
        let h = match i.kind {
            0 => 26.,
            1 => 34.,
            2 => 23.,
            _ => 28.,
        };
        place(
            i,
            12.,
            next_y,
            529.,
            h,
            if matches!(i.kind, 3..=5) { 215. } else { 0. },
        );
        next_y += h + 4.;
    }
    decorations.extend(items);
    decorations
}
