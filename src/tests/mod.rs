//! Тесты на ключевые правила мира, разбитые по доменам. Тестовые модули,
//! которым нужен доступ к приватной реализации, подключаются из исходников
//! через `#[path]`, но их файлы также хранятся в этой папке.
//! Включаются только в `cargo test` (через `#[cfg(test)] mod tests` в main.rs).

mod ai;
mod armor;
mod audio;
mod build;
mod clothes;
mod climate;
mod containers;
mod crafts;
mod crops;
mod entities;
mod fishing;
mod generation;
mod heightmap;
mod item_entity;
mod knowledge;
mod human;
mod rendering;
mod save;
mod settlement;
mod spatial;
mod time_scheduler;
mod vegetation;
mod world;
mod mest;
