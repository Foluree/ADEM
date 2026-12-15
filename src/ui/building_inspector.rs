//! Окно-инспектор постройки в наблюдателе. У построек с контейнером
//! показывает слоты и позволяет перетаскивать предметы внутри него и
//! выбрасывать их на землю — как в инспекторе существа. У шалаша вместо
//! слотов — список жителей: кто внутри (зелёным), кто снаружи (красным),
//! свободные места подписаны «пусто».
//!
//! Мир мутрует только применение команд: окно читает контейнер и ставит
//! `Command::ContainerMoveItem` / `Command::ContainerDropItem`. Окно живёт
//! в режиме наблюдателя; при захвате существа (режим игрока) закрывается.

use std::fmt::Write as _;

use bevy::input::mouse::MouseButton;
use bevy::picking::Pickable;
use bevy::prelude::*;

use crate::app::state::{ClockRes, CommandQueueRes, GameMode, GameState};
use crate::simulation::commands::Command;
use crate::simulation::containers;
use crate::simulation::entities::EntityState;
use crate::simulation::items::ItemStack;
use crate::simulation::objects::{BuildingKind, ObjectKind};
use crate::simulation::world::HUT_CAPACITY;
use crate::simulation::TilePos;
use crate::ui::bottom_panel::FitDone;
use crate::ui::icons::UiIcons;
use crate::ui::inventory::{DragGhost, GHOST_HALF};
use crate::ui::stations::{
    FurnaceArrowFill, FurnaceFlame, StationSlot, StationSlotCount, refresh_indicators,
    spawn_container_slots, station_title,
};
use crate::ui::style;
use crate::ui::{BlocksWorldInput, UiFont, cursor_over_node};

/// Плагин окна-инспектора постройки.
pub struct BuildingInspectorPlugin;

impl Plugin for BuildingInspectorPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<BuildingInspectorUi>().add_systems(
            Update,
            (
                sync_building_inspector,
                building_inspector_drag,
                // Порядок между перерисовками не важен, планировщик может выполнять их параллельно.
                (
                    refresh_building_inspector,
                    refresh_building_indicators,
                    refresh_hut_residents,
                ),
            ).chain(),
        );
    }
}

/// Открывается ли инспектор для постройки: контейнерные станции и шалаш
/// (у шалаша вместо слотов — список жителей).
pub(crate) fn inspectable(kind: ObjectKind) -> bool {
    containers::capacity(kind).is_some()
        || kind == ObjectKind::Building(BuildingKind::Hut)
}

/// Состояние окна-инспектора постройки. `open` — тайл постройки, чьё окно
/// должно быть видно; `shown` — тайл, для которого окно построено.
#[derive(Resource, Default)]
pub struct BuildingInspectorUi {
    /// Тайл постройки с открытым окном (для тултипов и ESC-цепочки).
    pub open: Option<TilePos>,
    shown: Option<TilePos>,
    /// Идущее перетаскивание стека (призрак под курсором). Реального
    /// снятия стека нет: перенос/выброс исполняются командой на отпускании.
    drag: Option<BuildingDrag>,
}

impl BuildingInspectorUi {
    /// Идёт ли перетаскивание.
    pub(crate) fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Перетаскивание в окне инспектора постройки: слот-источник и призрак.
struct BuildingDrag {
    from: usize,
    ghost: Entity,
}

/// Маркер корня окна инспектора постройки (сносится при закрытии).
#[derive(Component)]
pub(crate) struct BuildingInspectorRoot;

/// Панель окна (не фуллскрин-обёртка): отпускание перетаскивания за её
/// пределами выбрасывает предмет на землю.
#[derive(Component)]
struct BuildingInspectorPanel;

/// Часть строки жителя шалаша: `status == false` — id/пол/возраст/роль,
/// `status == true` — цветная подпись «внутри» / «снаружи».
#[derive(Component)]
struct HutResidentText {
    slot: usize,
    status: bool,
}

/// Синхронизирует окно с целью: открытие/переключение постройки
/// пересобирает окно, закрытие (ESC, повторный клик, смена режима,
/// удаление постройки) сносит корень.
fn sync_building_inspector(
    mut commands: Commands,
    state: Res<GameState>,
    mut ui: ResMut<BuildingInspectorUi>,
    font: Res<UiFont>,
    roots: Query<Entity, With<BuildingInspectorRoot>>,
) {
    // Окно живёт только в наблюдателе и только у инспектируемой постройки
    // (контейнер или шалаш); модальные меню (творческое, пауза) его
    // закрывают. Вид постройки нужен и для проверки, и для сборки окна —
    // ищем один раз.
    let target = if state.mode == GameMode::Observer && state.active_menu.is_none() {
        ui.open.and_then(|pos| {
            let kind = state.world.as_ref()?.object_at(pos)?.kind;
            inspectable(kind).then_some((pos, kind))
        })
    } else {
        None
    };
    let want = target.map(|(pos, _)| pos);
    // Пишем только при реальной смене.
    if ui.open != want {
        ui.open = want;
    }
    if ui.shown == want {
        return;
    }
    // Пересборка: старый корень сносится, призрак снимается (стек не
    // снимался — перенос исполняется только на отпускании).
    for root in &roots {
        commands.entity(root).despawn();
    }
    if let Some(drag) = ui.drag.take() {
        commands.entity(drag.ghost).despawn();
    }
    ui.shown = want;
    let Some((_, kind)) = target else {
        return;
    };
    spawn_building_inspector(&mut commands, kind, &font);
}

/// Строит окно инспектора постройки: заголовок и слоты контейнера по
/// раскладке вида либо список жителей у шалаша.
fn spawn_building_inspector(commands: &mut Commands, kind: ObjectKind, font: &UiFont) {
    commands
        .spawn((
            Node {
                position_type: PositionType::Absolute,
                top: Val::Px(0.0),
                left: Val::Px(0.0),
                right: Val::Px(0.0),
                bottom: Val::Px(0.0),
                align_items: AlignItems::Center,
                justify_content: JustifyContent::Center,
                ..default()
            },
            BuildingInspectorRoot,
            Pickable::IGNORE,
        ))
        .with_children(|overlay| {
            overlay
                .spawn((
                    Node {
                        flex_direction: FlexDirection::Column,
                        row_gap: Val::Px(10.0),
                        padding: UiRect::all(Val::Px(16.0)),
                        border: UiRect::all(Val::Px(1.0)),
                        ..default()
                    },
                    BackgroundColor(style::BACKGROUND),
                    BorderColor::from(style::BORDER),
                    BlocksWorldInput,
                    BuildingInspectorPanel,
                ))
                .with_children(|panel| {
                    panel.spawn((
                        Text::new(station_title(kind)),
                        TextFont {
                            font: font.0.clone().into(),
                            font_size: 20.0.into(),
                            ..default()
                        },
                        TextColor(style::TEXT),
                    ));
                    if kind == ObjectKind::Building(BuildingKind::Hut) {
                        spawn_hut_residents(panel, font);
                    } else {
                        spawn_container_slots(panel, font, kind);
                    }
                });
        });
}

/// Список жителей шалаша: постоянные строки на каждое место (2), текст
/// строк и цвет статуса обновляет `refresh_hut_residents` без пересборки
/// окна. Пустое место подписано «пусто».
fn spawn_hut_residents(panel: &mut ChildSpawnerCommands, font: &UiFont) {
    panel.spawn((
        Text::new("Жители"),
        TextFont {
            font: font.0.clone().into(),
            font_size: 13.0.into(),
            ..default()
        },
        TextColor(style::TEXT_DIM),
    ));
    panel
        .spawn(Node {
            flex_direction: FlexDirection::Column,
            row_gap: Val::Px(4.0),
            ..default()
        })
        .with_children(|list| {
            for slot in 0..HUT_CAPACITY {
                list.spawn(Node {
                    flex_direction: FlexDirection::Row,
                    align_items: AlignItems::Center,
                    column_gap: Val::Px(6.0),
                    ..default()
                })
                .with_children(|row| {
                    // Основная часть: id, пол, возраст, роль.
                    row.spawn((
                        Text::new("пусто"),
                        TextFont {
                            font: font.0.clone().into(),
                            font_size: 12.0.into(),
                            ..default()
                        },
                        TextColor(style::TEXT_DIM),
                        HutResidentText {
                            slot,
                            status: false,
                        },
                    ));
                    // Статус отдельным узлом: зелёный «внутри» / красный «снаружи».
                    row.spawn((
                        Text::new(""),
                        TextFont {
                            font: font.0.clone().into(),
                            font_size: 12.0.into(),
                            ..default()
                        },
                        TextColor(style::TEXT_DIM),
                        HutResidentText { slot, status: true },
                    ));
                });
            }
        });
}

/// Стек в слоте контейнера (только чтение).
fn stack_at(state: &GameState, pos: TilePos, index: usize) -> Option<ItemStack> {
    containers::container_at(state.world.as_ref()?, pos)?.get(index)
}

/// Перетаскивание стеков: ЛКМ над непустым слотом берёт стек «в руку»
/// (призрак), отпускание над другим слотом шлёт `ContainerMoveItem`, за
/// пределами окна — `ContainerDropItem`. ПКМ отменяет перетаскивание.
fn building_inspector_drag(
    mut commands: Commands,
    mouse: Res<ButtonInput<MouseButton>>,
    state: Res<GameState>,
    mut ui: ResMut<BuildingInspectorUi>,
    mut queue: ResMut<CommandQueueRes>,
    icons: Res<UiIcons>,
    windows: Query<&Window>,
    slots: Query<(&StationSlot, &ComputedNode, &UiGlobalTransform)>,
    panels: Query<(&ComputedNode, &UiGlobalTransform), With<BuildingInspectorPanel>>,
    mut ghosts: Query<(Entity, &mut Node), With<DragGhost>>,
) {
    let Some(pos) = ui.open else {
        return;
    };
    let Ok(window) = windows.single() else {
        return;
    };
    let cursor = window.cursor_position();

    // Отмена/завершение — до старта.
    if mouse.just_released(MouseButton::Right) {
        if let Some(drag) = ui.drag.take() {
            commands.entity(drag.ghost).despawn();
        }
        return;
    }
    if mouse.just_released(MouseButton::Left) {
        if let Some(drag) = ui.drag.take() {
            commands.entity(drag.ghost).despawn();
            finish_building_drag(&state, &mut queue, pos, drag, cursor, window, &slots, &panels);
        }
        return;
    }
    // Призрак следует за курсором.
    if ui.drag.is_some() && let Some(cursor) = cursor {
        for (_, mut node) in &mut ghosts {
            node.left = Val::Px(cursor.x - GHOST_HALF);
            node.top = Val::Px(cursor.y - GHOST_HALF);
        }
    }
    // Старт: ЛКМ над непустым слотом.
    if ui.drag.is_none()
        && mouse.just_pressed(MouseButton::Left)
        && let Some(cursor) = cursor
        && let Some(slot) = slot_under_cursor(window, &slots, cursor)
        && let Some(stack) = stack_at(&state, pos, slot)
    {
        let ghost = commands
            .spawn((
                Node {
                    position_type: PositionType::Absolute,
                    left: Val::Px(cursor.x - GHOST_HALF),
                    top: Val::Px(cursor.y - GHOST_HALF),
                    width: Val::Px(GHOST_HALF * 2.0),
                    height: Val::Px(GHOST_HALF * 2.0),
                    ..default()
                },
                ImageNode::new(icons.item(stack.kind).clone()),
                Pickable::IGNORE,
                GlobalZIndex(i32::MAX),
                DragGhost,
            ))
            .id();
        ui.drag = Some(BuildingDrag { from: slot, ghost });
    }
}

/// Индекс слота инспектора под курсором (хит-тест по UI-узлам слота).
fn slot_under_cursor(
    window: &Window,
    slots: &Query<(&StationSlot, &ComputedNode, &UiGlobalTransform)>,
    cursor: Vec2,
) -> Option<usize> {
    slots
        .iter()
        .find(|(_, computed, transform)| cursor_over_node(window, computed, transform, cursor))
        .map(|(slot, _, _)| slot.index)
}

/// Завершает перетаскивание: над слотом — перенос командой; вне окна —
/// выброс стека на землю; внутри окна мимо слота — отмена.
fn finish_building_drag(
    state: &GameState,
    queue: &mut CommandQueueRes,
    pos: TilePos,
    drag: BuildingDrag,
    cursor: Option<Vec2>,
    window: &Window,
    slots: &Query<(&StationSlot, &ComputedNode, &UiGlobalTransform)>,
    panels: &Query<(&ComputedNode, &UiGlobalTransform), With<BuildingInspectorPanel>>,
) {
    let Some(cursor) = cursor else {
        return;
    };
    // Существование слота-источника проверяет симуляция: стек могли забрать, пока его тащили.
    if stack_at(state, pos, drag.from).is_none() {
        return;
    }
    let target = slot_under_cursor(window, slots, cursor).filter(|to| *to != drag.from);
    if let Some(to) = target {
        queue.0.push(Command::ContainerMoveItem {
            pos,
            from: drag.from,
            to,
        });
        return;
    }
    // Внутри окна — просто отмена; снаружи — выброс на землю.
    let over_panel = panels
        .iter()
        .any(|(computed, transform)| cursor_over_node(window, computed, transform, cursor));
    if !over_panel {
        queue.0.push(Command::ContainerDropItem {
            pos,
            from: drag.from,
        });
    }
}

/// Перерисовка слотов из контейнера постройки. Пишет только реальные
/// изменения (как `refresh_slots` инвентаря); подписи ролей слотов не
/// трогает — обновляется только текст-счётчик (`StationSlotCount`).
fn refresh_building_inspector(
    mut commands: Commands,
    ui: Res<BuildingInspectorUi>,
    state: Res<GameState>,
    icons: Res<UiIcons>,
    mut slots: Query<(&StationSlot, &mut BorderColor, &Children)>,
    mut images: Query<&mut ImageNode>,
    mut counts: Query<&mut Text, With<StationSlotCount>>,
    // Буфер счётчика: форматирование без аллокации на каждый слот/кадр.
    mut scratch: Local<String>,
) {
    let Some(pos) = ui.open else {
        return;
    };
    let Some(world) = state.world.as_ref() else {
        return;
    };
    let Some(container) = containers::container_at(world, pos) else {
        return;
    };
    // Пустой слот — прозрачная 1×1 текстура из `ImageNode::default()`.
    // `Handle::default()` здесь не подходит: это белая заглушка.
    let empty_icon = ImageNode::default().image;
    let want_border = BorderColor::all(style::BORDER);
    for (slot, mut border, children) in &mut slots {
        let stack = container.get(slot.index);
        if *border != want_border {
            *border = want_border;
        }
        for child in children.iter() {
            if let Ok(mut image) = images.get_mut(child) {
                // Сравниваем заимствованный хендл: клонируем (refcount)
                // только при фактической смене иконки.
                let want_icon = stack
                    .map(|s| icons.item(s.kind))
                    .unwrap_or(&empty_icon);
                if &image.image != want_icon {
                    image.image = want_icon.clone();
                    commands.entity(child).remove::<FitDone>();
                }
            }
            if let Ok(mut text) = counts.get_mut(child) {
                scratch.clear();
                if let Some(s) = stack.filter(|s| s.count > 1) {
                    let _ = write!(scratch, "{}", s.count);
                }
                if text.as_str() != scratch.as_str() {
                    text.0.clone_from(&scratch);
                }
            }
        }
    }
}

/// Перерисовка списка жителей шалаша. Берёт заявленные места из мира,
/// показывает для каждого id/пол/возраст/роль и цветной статус; свободное
/// место — «пусто». Пишет текст и цвет только при реальном изменении.
fn refresh_hut_residents(
    ui: Res<BuildingInspectorUi>,
    state: Res<GameState>,
    mut rows: Query<(&HutResidentText, &mut Text, &mut TextColor)>,
    // Буфер строки: форматирование без аллокации на каждый житель/кадр.
    mut scratch: Local<String>,
) {
    let Some(pos) = ui.open else {
        return;
    };
    if rows.is_empty() {
        return;
    }
    let Some(world) = state.world.as_ref() else {
        return;
    };
    let residents = world.hut_residents(pos);

    for (row, mut text, mut color) in &mut rows {
        let id = residents[row.slot];
        let (want_text, want_color) = if row.status {
            if id == 0 {
                ("", style::TEXT_DIM)
            } else {
                let inside = world.entities.get(id).is_some_and(|entity| {
                    entity.state == EntityState::Lying && entity.pos.tile() == pos
                });
                if inside {
                    ("внутри", style::GREEN)
                } else {
                    ("снаружи", style::RED)
                }
            }
        } else if id == 0 {
            ("пусто", style::TEXT_DIM)
        } else {
            scratch.clear();
            if let Some(entity) = world.entities.get(id) {
                let role = entity
                    .mind
                    .as_ref()
                    .map_or("—", |mind| mind.social_role.label());
                let _ = write!(
                    scratch,
                    "Человек #{id} · пол: {} · возраст: {} лет · роль: {role}",
                    entity.gender.label(),
                    entity.age_years(),
                );
            } else {
                // Житель мог исчезнуть до ближайшей чистки заявок мира:
                // показываем хотя бы id, статус остаётся «снаружи».
                let _ = write!(scratch, "Человек #{id}");
            }
            (scratch.as_str(), style::TEXT)
        };
        if text.as_str() != want_text {
            text.0.clear();
            text.0.push_str(want_text);
        }
        if color.0 != want_color {
            color.0 = want_color;
        }
    }
}

/// Индикаторы печи (пламя/прогресс) в инспекторе — та же логика, что в окне станции.
fn refresh_building_indicators(
    ui: Res<BuildingInspectorUi>,
    state: Res<GameState>,
    clock: Res<ClockRes>,
    mut flames: Query<(&mut BackgroundColor, &FurnaceFlame)>,
    mut arrow_fills: Query<(&mut Node, &FurnaceArrowFill)>,
) {
    let Some(pos) = ui.open else {
        return;
    };
    let Some(kind) = state
        .world
        .as_ref()
        .and_then(|world| world.object_at(pos))
        .map(|object| object.kind)
    else {
        return;
    };
    refresh_indicators(kind, pos, &state, &clock, &mut flames, &mut arrow_fills);
}
