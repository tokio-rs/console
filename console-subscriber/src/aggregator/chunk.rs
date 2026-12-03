//! Splitting of an oversized instrument update into several smaller ones.
//!
//! The initial state sent to a new client holds every task, resource and
//! async op the aggregator still knows about. In a long running process with
//! many never-ending tasks that can be larger than the biggest message the
//! client accepts, and shortening the retention cannot help because it only
//! applies to entities that have already completed.
//!
//! The pieces produced here are ordinary updates. The client merges updates as
//! they arrive, so no change to the protocol is needed. An entity and its stats
//! always travel in the same piece, and tasks are placed before resources,
//! resources before async ops, and poll ops last, so a piece never refers to
//! something the client has not been given yet.

use std::collections::HashMap;

use console_api as proto;
use prost::Message;

/// Room taken by the tag and length prefix of one element of a repeated field.
const LIST_ENTRY_OVERHEAD: usize = 6;

/// Room taken by one entry of a `map<uint64, Stats>` field, on top of the
/// encoded stats: the entry's own tag and length, the key and the value's tag
/// and length.
const MAP_ENTRY_OVERHEAD: usize = 24;

/// Room kept free for the wrapper messages and the dropped event counters.
const WRAPPER_OVERHEAD: usize = 64;

type Update = proto::instrument::Update;

/// Splits `update` into pieces that each encode to at most `max_size` bytes.
///
/// A single entity that is larger than `max_size` by itself still gets a piece
/// of its own, there is nothing smaller to split it into. An update that
/// already fits is returned unchanged.
pub(super) fn split_update(mut update: Update, max_size: usize) -> Vec<Update> {
    if update.encoded_len() <= max_size {
        return vec![update];
    }

    let mut chunker = Chunker::new(update.now.take(), max_size);
    let tasks = update.task_update.take().unwrap_or_default();
    let mut resources = update.resource_update.take().unwrap_or_default();
    let async_ops = update.async_op_update.take().unwrap_or_default();

    // Metadata is needed to make sense of everything else, and the counters of
    // dropped events are sent once, so all of them go into the first piece.
    chunker.set_first(|first| {
        first.new_metadata = update.new_metadata.take();
        first.task_update = Some(proto::tasks::TaskUpdate {
            dropped_events: tasks.dropped_events,
            ..Default::default()
        });
        first.resource_update = Some(proto::resources::ResourceUpdate {
            dropped_events: resources.dropped_events,
            ..Default::default()
        });
        first.async_op_update = Some(proto::async_ops::AsyncOpUpdate {
            dropped_events: async_ops.dropped_events,
            ..Default::default()
        });
    });

    chunker.add_entities(
        tasks.new_tasks,
        tasks.stats_update,
        |task| task.id.as_ref().map(|id| id.id),
        |piece, task| {
            piece
                .task_update
                .get_or_insert_default()
                .new_tasks
                .push(task)
        },
        |piece, id, stats| {
            piece
                .task_update
                .get_or_insert_default()
                .stats_update
                .insert(id, stats);
        },
    );

    chunker.add_entities(
        resources.new_resources,
        resources.stats_update,
        |resource| resource.id.as_ref().map(|id| id.id),
        |piece, resource| {
            piece
                .resource_update
                .get_or_insert_default()
                .new_resources
                .push(resource)
        },
        |piece, id, stats| {
            piece
                .resource_update
                .get_or_insert_default()
                .stats_update
                .insert(id, stats);
        },
    );

    chunker.add_entities(
        async_ops.new_async_ops,
        async_ops.stats_update,
        |op| op.id.as_ref().map(|id| id.id),
        |piece, op| {
            piece
                .async_op_update
                .get_or_insert_default()
                .new_async_ops
                .push(op)
        },
        |piece, id, stats| {
            piece
                .async_op_update
                .get_or_insert_default()
                .stats_update
                .insert(id, stats);
        },
    );

    for op in std::mem::take(&mut resources.new_poll_ops) {
        let len = op.encoded_len() + LIST_ENTRY_OVERHEAD;
        chunker.add(len, |piece| {
            piece
                .resource_update
                .get_or_insert_default()
                .new_poll_ops
                .push(op)
        });
    }

    chunker.finish()
}

struct Chunker {
    max_size: usize,
    /// Timestamp copied into every piece.
    now: Option<prost_types::Timestamp>,
    /// Size reserved by an empty piece.
    base_size: usize,
    done: Vec<Update>,
    current: Update,
    current_size: usize,
    current_items: usize,
}

impl Chunker {
    fn new(now: Option<prost_types::Timestamp>, max_size: usize) -> Self {
        let empty = Update {
            now,
            ..Default::default()
        };
        let base_size = empty.encoded_len() + WRAPPER_OVERHEAD;
        Self {
            max_size,
            now,
            base_size,
            done: Vec::new(),
            current: empty,
            current_size: base_size,
            current_items: 0,
        }
    }

    /// Fills in fields that belong to the first piece only. The piece stays
    /// the first one as long as nothing has been added to it yet.
    fn set_first(&mut self, f: impl FnOnce(&mut Update)) {
        debug_assert!(self.done.is_empty() && self.current_items == 0);
        f(&mut self.current);
        self.current_size = self.current.encoded_len() + WRAPPER_OVERHEAD;
    }

    /// Adds an item that takes about `len` bytes, starting a new piece first
    /// if it would not fit into the current one.
    fn add(&mut self, len: usize, f: impl FnOnce(&mut Update)) {
        if self.current_items > 0 && self.current_size + len > self.max_size {
            self.flush();
        }
        f(&mut self.current);
        self.current_size += len;
        self.current_items += 1;
    }

    fn flush(&mut self) {
        let next = Update {
            now: self.now,
            ..Default::default()
        };
        self.done.push(std::mem::replace(&mut self.current, next));
        self.current_size = self.base_size;
        self.current_items = 0;
    }

    /// Adds every entity together with its stats, if it has any. Stats that
    /// have no matching entity are added on their own afterwards.
    fn add_entities<E: Message, S: Message>(
        &mut self,
        entities: Vec<E>,
        mut stats: HashMap<u64, S>,
        id_of: impl Fn(&E) -> Option<u64>,
        push_entity: impl Fn(&mut Update, E),
        push_stats: impl Fn(&mut Update, u64, S),
    ) {
        for entity in entities {
            let stats = id_of(&entity).and_then(|id| stats.remove(&id).map(|s| (id, s)));
            let mut len = entity.encoded_len() + LIST_ENTRY_OVERHEAD;
            if let Some((_, stats)) = &stats {
                len += stats.encoded_len() + MAP_ENTRY_OVERHEAD;
            }
            self.add(len, |piece| {
                push_entity(piece, entity);
                if let Some((id, stats)) = stats {
                    push_stats(piece, id, stats);
                }
            });
        }
        for (id, stats) in stats {
            let len = stats.encoded_len() + MAP_ENTRY_OVERHEAD;
            self.add(len, |piece| push_stats(piece, id, stats));
        }
    }

    fn finish(mut self) -> Vec<Update> {
        if self.current_items > 0 || self.done.is_empty() {
            self.done.push(self.current);
        }
        self.done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> Option<proto::Id> {
        Some(proto::Id { id: n })
    }

    fn task(n: u64) -> proto::tasks::Task {
        proto::tasks::Task {
            id: id(n),
            fields: vec![proto::Field {
                name: Some(proto::field::Name::StrName("task.name".into())),
                value: Some(proto::field::Value::StrVal("x".repeat(100))),
                metadata_id: None,
            }],
            ..Default::default()
        }
    }

    fn resource(n: u64) -> proto::resources::Resource {
        proto::resources::Resource {
            id: id(n),
            concrete_type: "x".repeat(50),
            ..Default::default()
        }
    }

    fn async_op(n: u64, resource: u64) -> proto::async_ops::AsyncOp {
        proto::async_ops::AsyncOp {
            id: id(n),
            resource_id: id(resource),
            source: "x".repeat(20),
            ..Default::default()
        }
    }

    fn task_stats() -> proto::tasks::Stats {
        proto::tasks::Stats {
            wakes: 7,
            ..Default::default()
        }
    }

    fn big_update(tasks: u64, resources: u64) -> Update {
        let mut update = Update {
            now: Some(prost_types::Timestamp {
                seconds: 5,
                nanos: 6,
            }),
            new_metadata: Some(proto::RegisterMetadata {
                metadata: vec![proto::register_metadata::NewMetadata {
                    id: Some(proto::MetaId { id: 1 }),
                    metadata: Some(proto::Metadata {
                        name: "runtime.spawn".into(),
                        ..Default::default()
                    }),
                }],
            }),
            ..Default::default()
        };
        let task_update = update.task_update.get_or_insert_default();
        task_update.dropped_events = 3;
        for n in 0..tasks {
            task_update.new_tasks.push(task(n));
            task_update.stats_update.insert(n, task_stats());
        }
        let resource_update = update.resource_update.get_or_insert_default();
        resource_update.dropped_events = 4;
        for n in 0..resources {
            resource_update.new_resources.push(resource(1000 + n));
        }
        resource_update.new_poll_ops.push(proto::resources::PollOp {
            resource_id: id(1000),
            ..Default::default()
        });
        let async_op_update = update.async_op_update.get_or_insert_default();
        async_op_update.dropped_events = 5;
        for n in 0..resources {
            async_op_update
                .new_async_ops
                .push(async_op(2000 + n, 1000 + n));
        }
        update
    }

    #[test]
    fn small_update_is_left_alone() {
        let update = big_update(2, 2);
        let size = update.encoded_len();
        let pieces = split_update(update.clone(), size);
        assert_eq!(pieces, vec![update]);
    }

    #[test]
    fn every_piece_fits() {
        let update = big_update(200, 50);
        let max = 4096;
        assert!(update.encoded_len() > 4 * max);

        let pieces = split_update(update, max);
        assert!(pieces.len() > 4);
        for (i, piece) in pieces.iter().enumerate() {
            assert!(
                piece.encoded_len() <= max,
                "piece {i} is {} bytes",
                piece.encoded_len()
            );
            assert_eq!(
                piece.now,
                Some(prost_types::Timestamp {
                    seconds: 5,
                    nanos: 6
                })
            );
        }
    }

    #[test]
    fn pieces_hold_everything_exactly_once() {
        let pieces = split_update(big_update(200, 50), 4096);

        let mut tasks = Vec::new();
        let mut task_stats = Vec::new();
        let mut resources = Vec::new();
        let mut async_ops = Vec::new();
        let mut poll_ops = 0;
        let mut dropped = (0, 0, 0);
        let mut metadata = 0;
        for piece in &pieces {
            metadata += piece
                .new_metadata
                .iter()
                .map(|m| m.metadata.len())
                .sum::<usize>();
            if let Some(t) = &piece.task_update {
                tasks.extend(t.new_tasks.iter().map(|t| t.id.as_ref().unwrap().id));
                task_stats.extend(t.stats_update.keys().copied());
                dropped.0 += t.dropped_events;
            }
            if let Some(r) = &piece.resource_update {
                resources.extend(r.new_resources.iter().map(|r| r.id.as_ref().unwrap().id));
                poll_ops += r.new_poll_ops.len();
                dropped.1 += r.dropped_events;
            }
            if let Some(a) = &piece.async_op_update {
                async_ops.extend(a.new_async_ops.iter().map(|a| a.id.as_ref().unwrap().id));
                dropped.2 += a.dropped_events;
            }
        }
        task_stats.sort_unstable();

        assert_eq!(tasks, (0..200).collect::<Vec<_>>());
        assert_eq!(task_stats, (0..200).collect::<Vec<_>>());
        assert_eq!(resources, (1000..1050).collect::<Vec<_>>());
        assert_eq!(async_ops, (2000..2050).collect::<Vec<_>>());
        assert_eq!(poll_ops, 1);
        assert_eq!(dropped, (3, 4, 5));
        assert_eq!(metadata, 1, "metadata must be sent once");
        assert!(pieces[0].new_metadata.is_some(), "metadata comes first");
    }

    #[test]
    fn stats_stay_with_their_task() {
        for piece in split_update(big_update(200, 0), 2048) {
            let Some(t) = piece.task_update else { continue };
            let mut ids: Vec<_> = t
                .new_tasks
                .iter()
                .map(|t| t.id.as_ref().unwrap().id)
                .collect();
            let mut stat_ids: Vec<_> = t.stats_update.keys().copied().collect();
            ids.sort_unstable();
            stat_ids.sort_unstable();
            assert_eq!(ids, stat_ids);
        }
    }

    #[test]
    fn referenced_entities_arrive_first() {
        let pieces = split_update(big_update(100, 40), 4096);
        let position = |wanted: &dyn Fn(&Update) -> bool| pieces.iter().rposition(wanted).unwrap();
        let last_task = position(&|p| {
            p.task_update
                .as_ref()
                .is_some_and(|t| !t.new_tasks.is_empty())
        });
        let first_resource = pieces
            .iter()
            .position(|p| {
                p.resource_update
                    .as_ref()
                    .is_some_and(|r| !r.new_resources.is_empty())
            })
            .unwrap();
        let last_resource = position(&|p| {
            p.resource_update
                .as_ref()
                .is_some_and(|r| !r.new_resources.is_empty())
        });
        let first_async_op = pieces
            .iter()
            .position(|p| {
                p.async_op_update
                    .as_ref()
                    .is_some_and(|a| !a.new_async_ops.is_empty())
            })
            .unwrap();
        let poll_op = position(&|p| {
            p.resource_update
                .as_ref()
                .is_some_and(|r| !r.new_poll_ops.is_empty())
        });
        let last_async_op = position(&|p| {
            p.async_op_update
                .as_ref()
                .is_some_and(|a| !a.new_async_ops.is_empty())
        });

        assert!(last_task <= first_resource);
        assert!(last_resource <= first_async_op);
        assert!(last_async_op <= poll_op);
    }

    #[test]
    fn an_item_bigger_than_the_limit_gets_its_own_piece() {
        let mut update = big_update(3, 0);
        update.task_update.as_mut().unwrap().new_tasks[1].fields[0].value =
            Some(proto::field::Value::StrVal("x".repeat(10_000)));
        let pieces = split_update(update, 1000);
        let big = pieces
            .iter()
            .filter(|p| p.encoded_len() > 1000)
            .collect::<Vec<_>>();
        assert_eq!(big.len(), 1);
        assert_eq!(big[0].task_update.as_ref().unwrap().new_tasks.len(), 1);
    }
}
