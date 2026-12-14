//! Тултипы предметов: всплывающее название при наведении на слот
//! инвентаря, клетку крафта или слот хотбара, в котором лежит предмет.
//! Под названием — характеристики предмета (урон, питательность,
//! скорость атаки), собранные и отформатированные при старте.
//!
//! Названия предметов — данные в `data/tooltips/items.json`.
//! Отсутствующий или битый файл не роняет игру — остаётся технический id предмета.

use std::collections::HashMap;

use bevy::picking::hover::Hovered;
use bevy::picking::Pickable;
use bevy::prelude::*;

use crate::app::state::{GameMode, GameState, MenuKind};
use crate::simulation::armor::protection_of;
use crate::simulation::containers;
use crate::simulation::crops::CropKind;
use crate::simulation::items::{HAND_ATTACK, ItemClass, ItemKind, SlotRef, ITEM_KIND_COUNT};
use crate::simulation::knowledge::{KnowledgeCatalog, KnowledgeSet};
use crate::simulation::time::TICKS_PER_SEC;
use crate::ui::UiFont;
use crate::ui::bottom_panel::{self, PanelAction};
use crate::ui::building_inspector::BuildingInspectorUi;
use crate::ui::creative::CreativeTile;
use crate::ui::inventory::{
    CraftBookRes, CraftResultSlot, CraftSlot, CraftingUi, InvSlot, InventoryUi, InventoryWindowSlot,
};
use crate::ui::stations::{SlotIndex, StationPlayerSlot, StationSlot, StationUi};
use crate::ui::style;
use serde::Deserialize;

pub struct TooltipPlugin;

impl Plugin for TooltipPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<ItemNames>()
            .init_resource::<ItemTooltipStats>()
            .add_systems(Startup, (load_item_names, build_item_tooltip_stats))
            .add_systems(Update, update_tooltip);
    }
}

/// Названия предметов, разложенные по дискриминанту `ItemKind`: вместо
/// поиска в `HashMap` по строковому id на каждый кадр/тултип — прямой
/// индекс массива. `lowercase` — те же названия в нижнем регистре для
/// поиска в творческом меню: `to_lowercase` на каждый ввод/кадр по 91
/// предмету был лишней работой в UI-потоке.
#[derive(Resource, Default)]
pub struct ItemNames {
    names: Vec<Option<String>>,
    lowercase: Vec<Option<String>>,
}

impl ItemNames {
    /// Название предмета. Нет записи в файле — технический id, чтобы
    /// новый предмет не оставался безымянным до правки данных.
    /// Возвращается заимствование: тултипы не аллоцируют строку на каждое
    /// наведение (текст копируется только при фактической смене названия).
    pub fn name(&self, kind: ItemKind) -> &str {
        self.names
            .get(kind as usize)
            .and_then(|name| name.as_deref())
            .unwrap_or_else(|| kind.id())
    }

    /// Название в нижнем регистре (кэш для поиска творческого меню).
    pub fn lower_name(&self, kind: ItemKind) -> &str {
        self.lowercase
            .get(kind as usize)
            .and_then(|name| name.as_deref())
            .unwrap_or_else(|| kind.id())
    }
}

/// Готовая строка характеристики: текст и цвет. Строки собираются при
/// старте, чтобы тултип не форматировал числа и не подбирал цвета при
/// каждом наведении.
struct StatLine {
    text: String,
    color: Color,
}

/// Характеристики одного вида предмета в порядке отображения.
#[derive(Default)]
struct ItemStats {
    lines: Vec<StatLine>,
}

/// Кэш расширенных тултипов по дискриминанту `ItemKind`: прямой индекс
/// массива вместо вычисления урона/питательности/скорости на кадр.
#[derive(Resource, Default)]
struct ItemTooltipStats {
    items: Vec<ItemStats>,
}

impl ItemTooltipStats {
    /// Строки характеристик предмета; пустой срез — показывать нечего.
    fn lines(&self, kind: ItemKind) -> &[StatLine] {
        self.items
            .get(kind as usize)
            .map(|stats| stats.lines.as_slice())
            .unwrap_or(&[])
    }

    /// Считает характеристики всех видов. Урон и питательность берутся
    /// из каталога; скорость атаки — из кулдауна оружия, у инструмента
    /// без своих `weapon_stats` — из удара рукой.
    fn generate() -> Self {
        let mut items = Vec::with_capacity(ITEM_KIND_COUNT);
        for (index, kind) in ItemKind::ALL.into_iter().enumerate() {
            debug_assert_eq!(kind as usize, index, "порядок ItemKind::ALL");
            let weapon = kind.weapon_stats();
            let mut lines = Vec::with_capacity(4);
            if let Some(weapon) = weapon {
                lines.push(StatLine {
                    text: format!("Сила атаки: {:.1}", weapon.damage),
                    color: style::STAT_DAMAGE,
                });
            }
            if matches!(kind.class(), ItemClass::Armor(_)) {
                lines.push(StatLine {
                    text: format!("Броня: {:.1}", protection_of(kind)),
                    color: style::STAT_ARMOR,
                });
            }
            let food = kind.food_value();
            if food > 0.0 {
                lines.push(StatLine {
                    text: format!("Питательность: {:.1}", food),
                    color: style::STAT_FOOD,
                });
            }
            if kind.tool_class().is_some() {
                let cooldown = weapon
                    .map_or(HAND_ATTACK.cooldown_ticks, |stats| stats.cooldown_ticks);
                let per_second = TICKS_PER_SEC as f32 / cooldown as f32;
                lines.push(StatLine {
                    text: format!("Скорость атаки: {:.1}", per_second),
                    color: style::STAT_ATTACK_SPEED,
                });
            }
            if CropKind::from_seed_item(kind).is_some() {
                lines.push(StatLine {
                    text: "Можно посадить".to_owned(),
                    color: style::PLANTABLE,
                });
            }
            items.push(ItemStats { lines });
        }
        Self { items }
    }
}

/// Заполняет кэш один раз при старте.
fn build_item_tooltip_stats(mut cache: ResMut<ItemTooltipStats>) {
    *cache = ItemTooltipStats::generate();
}

#[derive(Deserialize, Default)]
struct ItemsFile {
    #[serde(default)]
    items: Vec<ItemEntry>,
}

#[derive(Deserialize)]
struct ItemEntry {
    id: String,
    name: String,
}

/// Читает названия один раз при старте. Ошибка файла — предупреждение в
/// лог, игра работает с id-названиями.
fn load_item_names(mut commands: Commands) {
    let mut names = ItemNames {
        names: vec![None; ITEM_KIND_COUNT],
        lowercase: vec![None; ITEM_KIND_COUNT],
    };
    match std::fs::read_to_string("data/tooltips/items.json")
        .map_err(|e| e.to_string())
        .and_then(|text| serde_json::from_str::<ItemsFile>(&text).map_err(|e| e.to_string()))
    {
        Ok(file) => {
            let mut by_id: HashMap<String, String> = file
                .items
                .into_iter()
                .map(|entry| (entry.id, entry.name))
                .collect();
            let mut loaded = 0;
            for kind in ItemKind::ALL {
                if let Some(name) = by_id.remove(kind.id()) {
                    // Поиск творческого меню идёт по предпосчитанному
                    // нижнему регистру: `to_lowercase` на каждый ввод по
                    // всем 91 предметам не нужен.
                    names.lowercase[kind as usize] = Some(name.to_lowercase());
                    names.names[kind as usize] = Some(name);
                    loaded += 1;
                }
            }
            debug!("Загружено названий предметов: {loaded}");
        }
        Err(error) => {
            warn!("Тултипы: data/tooltips/items.json не прочитан ({error}); названия предметов = id");
        }
    }
    commands.insert_resource(names);
}

/// Что показать в тултипе: предмет с характеристиками или служебную
/// подпись (кнопка панели, роль пустого слота станции). `LockedItem` —
/// результат крафта, рецепт которого заблокирован знаниями; набор хранит
/// только недостающие индексы и служит ключом перестройки тултипа.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TooltipTarget {
    Text(&'static str),
    Item(ItemKind),
    LockedItem(ItemKind, KnowledgeSet),
}

/// Маркер узла тултипа и его текущее содержимое: пересборка дочерних
/// узлов идёт только при смене наведённого предмета, не каждый кадр.
#[derive(Component)]
struct TooltipNode(TooltipTarget);

/// Смещение тултипа от курсора, px (право-низ, как подсказка у курсора).
const TOOLTIP_OFFSET: f32 = 16.0;

/// Показывает тултип над слотом с предметом. Кадр без наведённого слота с
/// предметом — тултипа нет. Перетаскивание стека скрывает тултип: под
/// курсором «виртуальная рука», а не содержимое слота.
fn update_tooltip(
    mut commands: Commands,
    windows: Query<&Window>,
    state: Res<GameState>,
    inv: Res<InventoryUi>,
    craft: Res<CraftingUi>,
    book: Res<CraftBookRes>,
    (station, inspector, building): (
        Res<StationUi>,
        Res<crate::ui::inspector::InspectorUi>,
        Res<BuildingInspectorUi>,
    ),
    names: Res<ItemNames>,
    stats: Res<ItemTooltipStats>,
    font: Res<UiFont>,
    inv_slots: Query<(&InvSlot, Has<InventoryWindowSlot>, &Hovered)>,
    craft_slots: Query<(&CraftSlot, &Hovered)>,
    result_slots: Query<&Hovered, With<CraftResultSlot>>,
    // Слоты всех окон и кнопки панели редактора одним параметром-кортежем:
    // у систем Bevy предел в 16 параметров.
    (creative_tiles, station_slots, station_player_slots, inspector_slots, panel_buttons): (
        Query<(&CreativeTile, &Hovered)>,
        Query<(&StationSlot, &Hovered)>,
        Query<(&StationPlayerSlot, &SlotIndex, &Hovered)>,
        Query<(&crate::ui::inspector::InspectorSlot, &Hovered)>,
        Query<(&PanelAction, &Hovered)>,
    ),
    mut tooltips: Query<(Entity, &mut Node, &TooltipNode, Option<&Children>)>,
) {
    // Модальные меню поверх всего (деревья, пауза): тултип слота под ними
    // вылезал бы поверх полноэкранного фона — спрайтов под курсором там
    // нет и показывать нечего. Творческое меню — исключение: у его плиток
    // есть тултипы.
    if state.active_menu.is_some() && state.active_menu != Some(MenuKind::Creative) {
        for (entity, _, _, _) in &mut tooltips {
            commands.entity(entity).despawn();
        }
        return;
    }
    let Ok(window) = windows.single() else {
        return;
    };
    let Some(cursor) = window.cursor_position() else {
        for (entity, _, _, _) in &mut tooltips {
            commands.entity(entity).despawn();
        }
        return;
    };
    let target = hovered_tooltip(
        &state,
        &inv,
        &craft,
        &book,
        state.controlled_mind(),
        &station,
        inspector.open,
        &building,
        &inv_slots,
        &craft_slots,
        &result_slots,
        &creative_tiles,
        &station_slots,
        &inspector_slots,
        &station_player_slots,
        &panel_buttons,
    );

    let Some(target) = target else {
        for (entity, _, _, _) in &mut tooltips {
            commands.entity(entity).despawn();
        }
        return;
    };

    let left = cursor.x + TOOLTIP_OFFSET;
    let top = cursor.y + TOOLTIP_OFFSET;
    let catalog = state.world.as_ref().map(|world| &world.knowledge);
    let Some((entity, mut node, current, children)) = tooltips.iter_mut().next() else {
        commands
            .spawn((
                Node {
                    position_type: PositionType::Absolute,
                    left: Val::Px(left),
                    top: Val::Px(top),
                    flex_direction: FlexDirection::Column,
                    row_gap: Val::Px(4.0),
                    padding: UiRect::all(Val::Px(6.0)),
                    ..default()
                },
                BackgroundColor(style::BACKGROUND),
                BorderColor::all(style::BORDER),
                // Тултип следует за курсором и не должен перехватывать
                // наведение/клики у слота под ним.
                Pickable::IGNORE,
                // Поверх панелей и модальных меню (творческое меню тоже
                // показывает тултипы своих плиток).
                GlobalZIndex(i32::MAX - 1),
                TooltipNode(target),
            ))
            .with_children(|tip| {
                spawn_tooltip_content(tip, target, &names, &stats, catalog, &font);
            });
        return;
    };

    // Тултип уже на экране: двигаем узел; содержимое меняется только
    // при переходе на другой предмет/подпись.
    node.left = Val::Px(left);
    node.top = Val::Px(top);
    if current.0 == target {
        return;
    }
    if let Some(children) = children {
        for child in children.iter() {
            commands.entity(child).despawn();
        }
    }
    commands
        .entity(entity)
        .insert(TooltipNode(target))
        .with_children(|tip| {
            spawn_tooltip_content(tip, target, &names, &stats, catalog, &font);
        });
}

/// Строит заголовок и строки характеристик. Все строки уже отформатированы
/// в ресурсе-кэше, поэтому здесь только копирование текста в узлы.
/// У заблокированного рецепта в конец добавляется красное предупреждение
/// и жёлтый список недостающих технологий.
fn spawn_tooltip_content(
    tip: &mut ChildSpawnerCommands,
    target: TooltipTarget,
    names: &ItemNames,
    stats: &ItemTooltipStats,
    catalog: Option<&KnowledgeCatalog>,
    font: &UiFont,
) {
    let (title, lines, locked) = match target {
        TooltipTarget::Text(text) => (text, &[][..], None),
        TooltipTarget::Item(kind) => (names.name(kind), stats.lines(kind), None),
        TooltipTarget::LockedItem(kind, missing) => {
            (names.name(kind), stats.lines(kind), Some(missing))
        }
    };
    tip.spawn((
        Text::new(title),
        TextFont {
            font: font.0.clone().into(),
            font_size: 14.0.into(),
            ..default()
        },
        TextColor(style::TEXT),
    ));
    if !lines.is_empty() {
        spawn_tooltip_separator(tip);
        for line in lines {
            tip.spawn((
                Text::new(line.text.clone()),
                TextFont {
                    font: font.0.clone().into(),
                    font_size: 13.0.into(),
                    ..default()
                },
                TextColor(line.color),
            ));
        }
    }
    let Some(missing) = locked else {
        return;
    };
    spawn_tooltip_separator(tip);
    tip.spawn((
        Text::new("Рецепт не изучен!"),
        TextFont {
            font: font.0.clone().into(),
            font_size: 13.0.into(),
            ..default()
        },
        TextColor(style::RED),
    ));
    let Some(catalog) = catalog else {
        return;
    };
    let mut required = String::new();
    missing.for_each(|index| {
        let Some(info) = catalog.get(index) else {
            return;
        };
        if !required.is_empty() {
            required.push_str(", ");
        }
        required.push_str(&info.name);
    });
    if required.is_empty() {
        return;
    }
    // Название требования — жёлтым, подпись «Требуется:» — красным.
    tip.spawn(Node {
        flex_direction: FlexDirection::Row,
        column_gap: Val::Px(4.0),
        ..default()
    })
    .with_children(|row| {
        row.spawn((
            Text::new("Требуется:"),
            TextFont {
                font: font.0.clone().into(),
                font_size: 13.0.into(),
                ..default()
            },
            TextColor(style::RED),
        ));
        // Жёлтый текст требуемых технологий в подсказке о запрете крафта
        row.spawn((
            Text::new(required),
            TextFont {
                font: font.0.clone().into(),
                font_size: 13.0.into(),
                ..default()
            },
            TextColor(style::YELLOW),
        ));
    });
}

/// Тонкая линия-разделитель на всю ширину тултипа.
fn spawn_tooltip_separator(tip: &mut ChildSpawnerCommands) {
    tip.spawn((
        Node {
            width: Val::Percent(100.0),
            height: Val::Px(1.0),
            ..default()
        },
        BackgroundColor(style::BORDER),
    ));
}

/// Цель тултипа под курсором, если такая есть.
fn hovered_tooltip(
    state: &GameState,
    inv: &InventoryUi,
    craft: &CraftingUi,
    book: &CraftBookRes,
    mind: Option<&crate::simulation::entities::HumanMind>,
    station: &StationUi,
    inspector_open: Option<u64>,
    building: &BuildingInspectorUi,
    inv_slots: &Query<(&InvSlot, Has<InventoryWindowSlot>, &Hovered)>,
    craft_slots: &Query<(&CraftSlot, &Hovered)>,
    result_slots: &Query<&Hovered, With<CraftResultSlot>>,
    creative_tiles: &Query<(&CreativeTile, &Hovered)>,
    station_slots: &Query<(&StationSlot, &Hovered)>,
    inspector_slots: &Query<(&crate::ui::inspector::InspectorSlot, &Hovered)>,
    station_player_slots: &Query<(&StationPlayerSlot, &SlotIndex, &Hovered)>,
    panel_buttons: &Query<(&PanelAction, &Hovered)>,
) -> Option<TooltipTarget> {
    if inv.drag.is_some() || station.drag.is_some() || building.is_dragging() {
        return None;
    }
    // Ховер берётся из Bevy picking (`Hovered`): слоты и кнопки уже носят
    // этот компонент, и он обновляется движком.

    // Нижняя панель редактора: названия категорий, инструментов и линз.
    // Панель живёт в наблюдателе (в режиме игрока она скрыта), тултип
    // не нужен поверх модальных меню.
    if state.mode == GameMode::Observer
        && state.active_menu.is_none()
        && let Some((action, _)) = panel_buttons.iter().find(|(_, hovered)| hovered.get())
    {
        // Над кнопкой панели показывается только её название (у плиток
        // времени названия нет — они подписаны сами).
        return bottom_panel::panel_action_tooltip(action).map(TooltipTarget::Text);
    }

    // Окно инспектора: слот показывает название предмета из инвентаря выбранного существа.
    if let Some(id) = inspector_open
        && let Some((slot, _)) = inspector_slots
            .iter()
            .find(|(_, hovered)| hovered.get())
    {
        let slot_ref = crate::simulation::items::SlotRef {
            area: slot.area,
            index: slot.index,
        };
        if let Some(stack) = state
            .world
            .as_ref()
            .and_then(|world| world.entities.get(id))
            .and_then(|e| e.mind.as_ref())
            .and_then(|m| m.inventory.get(slot_ref))
        {
            return Some(TooltipTarget::Item(stack.kind));
        }
        return None;
    }

    // Творческое меню: плитка показывает название своего предмета.
    if state.active_menu == Some(MenuKind::Creative) {
        let (tile, _) = creative_tiles
            .iter()
            .find(|(_, hovered)| hovered.get())?;
        return Some(TooltipTarget::Item(tile.kind));
    }
    if state.active_menu.is_some() {
        return None;
    }

    // Окно инспектора постройки: слот показывает предмет из контейнера,
    // пустой слот печи/костра — подсказку роли.
    if let Some(pos) = building.open
        && let Some(world) = state.world.as_ref()
        && let Some(kind) = world.object_at(pos).map(|object| object.kind)
        && let Some((slot, _)) = station_slots
            .iter()
            .find(|(_, hovered)| hovered.get())
    {
        let stack = containers::container_at(world, pos).and_then(|c| c.get(slot.index));
        return Some(match stack {
            Some(stack) => TooltipTarget::Item(stack.kind),
            None => TooltipTarget::Text(containers::slot_hint(kind, slot.index)?),
        });
    }

    // Окно станции: пустой слот показывает роль («Топливо», «Только уголь»),
    // занятый — название предмета, как остальные слоты.
    if station.open {
        if let Some(kind) = station.kind
            && let Some((slot, _)) = station_slots
                .iter()
                .find(|(_, hovered)| hovered.get())
        {
            let stack = state
                .world
                .as_ref()
                .and_then(|world| containers::container_at(world, station.pos?))
                .and_then(|container| container.get(slot.index));
            return Some(match stack {
                Some(stack) => TooltipTarget::Item(stack.kind),
                None => TooltipTarget::Text(containers::slot_hint(kind, slot.index)?),
            });
        }
        if let Some((_, index, _)) = station_player_slots
            .iter()
            .find(|(_, _, hovered)| hovered.get())
            && let Some(stack) = mind.and_then(|m| m.inventory.items.get(index.0).copied().flatten())
        {
            return Some(TooltipTarget::Item(stack.kind));
        }
        return None;
    }

    let p = mind?;

    // Слот результата крафта: название подобранного рецепта. Если знаний
    // не хватает — в тултип добавляется предупреждение.
    if inv.open
        && result_slots.iter().any(|hovered| hovered.get())
        && let Some(recipe) = book.0.matching_recipe(&craft.slots)
    {
        if let Some(world) = state.world.as_ref() {
            let missing = recipe.missing_knowledge(&p.knowledge, &world.knowledge);
            if !missing.is_empty() {
                return Some(TooltipTarget::LockedItem(recipe.result.kind, missing));
            }
        }
        return Some(TooltipTarget::Item(recipe.result.kind));
    }

    // Клетки крафта (окно инвентаря открыто, иначе клеток не существует).
    if inv.open
        && let Some(stack) = craft_slots
            .iter()
            .find(|(_, hovered)| hovered.get())
            .and_then(|(slot, _)| craft.slots.get(slot.index).copied().flatten())
    {
        return Some(TooltipTarget::Item(stack.kind));
    }

    // Слоты инвентаря и хотбара (оба носят InvSlot). Слоты окна живут,
    // только пока окно открыто; хотбар виден в режиме игрока — скрытый
    // (Display::None) хотбар picking не подсвечивает.
    for (slot, window_slot, hovered) in inv_slots {
        if !hovered.get() {
            continue;
        }
        let visible = if window_slot { inv.open } else { state.mode == GameMode::Player };
        if !visible {
            continue;
        }
        let stack = p.inventory.get(SlotRef {
            area: slot.area,
            index: slot.index,
        })?;
        return Some(TooltipTarget::Item(stack.kind));
    }
    None
}
