use crate::*;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Checkpoint {
    pub observation: Observation,
    /// Which logical strip each observed incarnation belonged to.
    pub bindings: BTreeMap<String, Id>,
}

#[derive(Clone, Debug)]
pub struct Reconciled {
    pub scene: Scene,
    pub conflicts: Vec<Conflict>,
    pub bindings: BTreeMap<String, Id>,
    pub external: BTreeMap<Id, (f32, bool)>,
}

pub fn runtime_key(id: &RuntimeId) -> String {
    format!("{}:{}", id.epoch, id.serial)
}

/// Absent or recreated nodes have no deletion semantics. Only comparable, surviving
/// incarnations can provide evidence that a route was removed while the controller was offline.
pub fn reconcile(
    saved: &Scene,
    baseline: &Checkpoint,
    actual: &Observation,
    existing: &[Conflict],
) -> Reconciled {
    let mut result = Reconciled {
        scene: saved.clone(),
        // Older versions suspended recreated or indistinguishable streams.
        // Clear those notices so already affected playback can resume.
        conflicts: existing
            .iter()
            .filter(|c| {
                c.message != "Stream was recreated; outside routing intent cannot be inferred"
                    && c.message != "Returning streams are indistinguishable; saved settings were not assigned"
            })
            .cloned()
            .collect(),
        bindings: BTreeMap::new(),
        external: BTreeMap::new(),
    };
    for input in &actual.inputs {
        if input.channels.is_empty()
            || result
                .scene
                .strips
                .iter()
                .any(|s| s.input_key.as_ref() == Some(&input.key))
        {
            continue;
        }
        let mut strip = Strip::new(
            if input.name.is_empty() {
                &input.key
            } else {
                &input.name
            },
            StripKind::Input,
            input.channels.clone(),
        );
        strip.input_key = Some(input.key.clone());
        // New inputs are deliberately unrouted, including to speakers.
        result.scene.strips.push(strip);
    }
    if !actual.inputs.is_empty()
        && !result
            .scene
            .strips
            .iter()
            .any(|s| s.kind == StripKind::VirtualMic)
    {
        let mut mic = Strip::new(
            "Alixer Microphone",
            StripKind::VirtualMic,
            vec!["FL".into(), "FR".into()],
        );
        mic.output_key = Some(MICROPHONE_KEY.into());
        result.scene.strips.push(mic);
    }
    for output in &actual.outputs {
        if output.channels.is_empty() {
            continue;
        }
        if let Some(strip) = result
            .scene
            .strips
            .iter_mut()
            .find(|s| s.output_key.as_ref() == Some(&output.key))
        {
            if strip.output_original_name.is_none() && strip.output_name_override.is_none() {
                strip.output_original_name = Some(if output.name.is_empty() {
                    output.key.clone()
                } else {
                    output.name.clone()
                });
            }
            let max = output
                .channel_volumes
                .iter()
                .copied()
                .fold(0.0_f32, f32::max);
            if max > 0.0 && output.channel_volumes.len() == strip.channels.len() {
                strip.output_balance = output.channel_volumes.iter().map(|v| v / max).collect();
            }
            let previous = baseline
                .observation
                .outputs
                .iter()
                .find(|o| o.key == output.key);
            if strip.output_name_override.is_none()
                && previous.is_some_and(|o| o.name != output.name)
                && !output.name.is_empty()
            {
                strip.name = output.name.clone();
                strip.output_original_name = Some(output.name.clone());
            }
            if previous.is_none_or(|o| {
                o.volume != output.volume || o.control_revision != output.control_revision
            }) {
                strip.gain = output.volume.clamp(0.0, 4.0);
            }
            if previous.is_none_or(|o| {
                o.mute != output.mute || o.control_revision != output.control_revision
            }) {
                strip.mute = output.mute;
            }
            // Retain the saved layout and inserts if the endpoint changes profile.
            // Port-name checks in the backend prevent routing a saved channel to another channel.
        } else {
            let mut strip = Strip::new(
                if output.name.is_empty() {
                    &output.key
                } else {
                    &output.name
                },
                StripKind::Output,
                output.channels.clone(),
            );
            strip.output_key = Some(output.key.clone());
            strip.output_original_name = Some(strip.name.clone());
            let max = output
                .channel_volumes
                .iter()
                .copied()
                .fold(0.0_f32, f32::max);
            strip.output_balance = if max > 0.0 {
                output.channel_volumes.iter().map(|v| v / max).collect()
            } else {
                vec![1.0; strip.channels.len()]
            };
            strip.gain = output.volume.clamp(0.0, 4.0);
            strip.mute = output.mute;
            result.scene.strips.push(strip);
        }
    }
    // Old releases saved individual event strips. Replace those with one
    // persistent controller, leaving ordinary applications and their mix intact.
    let old_events: BTreeSet<_> = result.scene.strips.iter()
        .filter(|s| s.kind == StripKind::Stream && s.identity.as_ref().is_some_and(Identity::is_system_sound))
        .map(|s| s.id).collect();
    result.scene.strips.retain(|s| !old_events.contains(&s.id));
    result.scene.routes.retain(|r| !old_events.contains(&r.source));
    result.conflicts.retain(|c| c.strip.is_none_or(|id| !old_events.contains(&id)));
    let system = result.scene.strips.iter().find(|s| s.kind == StripKind::SystemSounds)
        .cloned().unwrap_or_else(|| Strip::new("System sounds", StripKind::SystemSounds, vec!["FL".into(), "FR".into()]));
    let saved_index: BTreeMap<Id, usize> = saved
        .strips
        .iter()
        .enumerate()
        .map(|(idx, s)| (s.id, idx))
        .collect();
    let baseline_bound_ids: BTreeSet<Id> = baseline.bindings.values().copied().collect();
    let baseline_streams: BTreeMap<(&str, &str), &StreamObservation> = baseline
        .observation
        .streams
        .iter()
        .map(|s| ((s.runtime.epoch.as_str(), s.runtime.serial.as_str()), s))
        .collect();
    let actual_outputs: BTreeSet<&str> = actual.outputs.iter().map(|o| o.key.as_str()).collect();
    // Concurrent streams with identical identity share one strip instead of
    // multiplying anonymous channels (e.g. Chromium/WebRTC playback pipelines).
    let mut exact_by_identity: BTreeMap<&Identity, Id> = BTreeMap::new();
    for s in &actual.streams {
        if s.identity.is_system_sound() {
            continue;
        }
        let key = runtime_key(&s.runtime);
        if let Some(&id) = baseline
            .bindings
            .get(&key)
            .filter(|id| saved_index.contains_key(id))
        {
            exact_by_identity
                .entry(&s.identity)
                .and_modify(|current| {
                    if saved_index.get(&id) < saved_index.get(current) {
                        *current = id;
                    }
                })
                .or_insert(id);
        }
    }
    let mut resolved_by_identity: BTreeMap<&Identity, Id> = BTreeMap::new();
    for stream in &actual.streams {
        let key = runtime_key(&stream.runtime);
        if stream.identity.is_system_sound() {
            result.bindings.insert(key, system.id);
            continue;
        }
        let id = if let Some(&id) = resolved_by_identity.get(&stream.identity) {
            id
        } else if let Some(&id) = exact_by_identity.get(&stream.identity) {
            resolved_by_identity.insert(&stream.identity, id);
            id
        } else {
            let candidates: Vec<_> = saved
                .strips
                .iter()
                .filter(|s| {
                    s.kind == StripKind::Stream && s.identity.as_ref() == Some(&stream.identity)
                })
                .map(|s| s.id)
                .collect();
            let recent: Vec<_> = candidates
                .iter()
                .copied()
                .filter(|id| baseline_bound_ids.contains(id))
                .collect();
            let id = if candidates.len() == 1 {
                candidates[0]
            } else if recent.len() == 1 {
                recent[0]
            } else if let Some(&first) = candidates.first().filter(|&&first| {
                !existing
                    .iter()
                    .any(|c| c.strip.is_some_and(|id| candidates.contains(&id)))
                    && candidates
                        .iter()
                        .all(|&other| equivalent_mix(saved, first, other))
            }) {
                // Indistinguishable saved mixes are interchangeable. Reuse one
                // slot instead of growing history across restarts.
                first
            } else {
                // Ambiguous saved mixes are not guessed between. Use one
                // independent default strip for the returning stream group.
                let mut strip = Strip::new(
                    &stream.identity.name,
                    StripKind::Stream,
                    stream.identity.channels.clone(),
                );
                strip.identity = Some(stream.identity.clone());
                let id = strip.id;
                result.scene.strips.push(strip);
                let initial_targets = actual
                    .streams
                    .iter()
                    .find(|s| s.identity == stream.identity && !s.targets.is_empty())
                    .map_or(stream.targets.as_slice(), |s| s.targets.as_slice());
                replace_outputs(&mut result.scene, id, initial_targets);
                id
            };
            resolved_by_identity.insert(&stream.identity, id);
            id
        };
        result.bindings.insert(key, id);
        result.external.insert(id, (stream.volume, stream.mute));
    }
    let connected_strips: BTreeSet<Id> = actual
        .streams
        .iter()
        .filter_map(|stream| {
            let id = *result.bindings.get(&runtime_key(&stream.runtime))?;
            (stream.managed == Some(id) || !stream.targets.is_empty()).then_some(id)
        })
        .collect();
    for stream in &actual.streams {
        if stream.identity.is_system_sound() {
            continue;
        }
        let key = runtime_key(&stream.runtime);
        let Some(&id) = result.bindings.get(&key) else {
            continue;
        };
        let previous = baseline_streams
            .get(&(stream.runtime.epoch.as_str(), stream.runtime.serial.as_str()))
            .copied();
        // A managed ingress, including shutdown parking, is not evidence of a user reroute.
        if stream.managed == Some(id)
            || stream
                .targets
                .iter()
                .any(|(name, _, _)| name.starts_with("alixer."))
        {
            continue;
        }
        // A recreated stream's initial targets come from the session manager, not
        // evidence of an outside edit. Without a previous incarnation, keep its
        // saved routes and let the mixer reclaim it.
        if let Some(previous) = previous {
            if previous.targets != stream.targets && !stream.targets.is_empty() {
                // A change with all targets available and no old target loss is unambiguous
                // in topology. If a previous hardware target vanished, keep both choices.
                let old_output_lost = previous
                    .targets
                    .iter()
                    .filter(|(n, _, _)| !n.starts_with("alixer."))
                    .any(|(n, _, _)| !actual_outputs.contains(n.as_str()));
                if old_output_lost {
                    conflict(
                        &mut result.conflicts,
                        Some(id),
                        "Output loss or outside routing edit: current routing is preserved",
                        &stream.targets,
                    );
                } else {
                    replace_outputs(&mut result.scene, id, &stream.targets);
                    result.conflicts.retain(|c| c.strip != Some(id));
                }
            } else if previous.targets != stream.targets
                && stream.targets.is_empty()
                && !connected_strips.contains(&id)
            {
                conflict(
                    &mut result.conflicts,
                    Some(id),
                    "Stream is disconnected; preserve current silence until resolved",
                    &stream.targets,
                );
            }
        }
    }
    if !result.scene.strips.iter().any(|s| s.kind == StripKind::SystemSounds) {
        result.scene.strips.push(system);
    }
    if result.scene != *saved {
        result.scene.revision = saved.revision + 1;
    }
    result
}

fn equivalent_mix(scene: &Scene, a: Id, b: Id) -> bool {
    let mut left = scene.strip(a).expect("candidate exists").clone();
    let right = scene.strip(b).expect("candidate exists");
    left.id = b;
    if &left != right { return false; }
    let routes = |id| {
        let mut routes: Vec<_> = scene.routes.iter().filter(|r| r.source == id)
            .map(|r| (r.destination.clone(), r.source_channel, r.target_channel, r.gain, r.tap))
            .collect();
        routes.sort_by(|a, b| (&a.0, a.1, a.2).cmp(&(&b.0, b.1, b.2)));
        routes
    };
    routes(a) == routes(b)
}

fn conflict(
    conflicts: &mut Vec<Conflict>,
    strip: Option<Id>,
    message: &str,
    current: &[(String, usize, usize)],
) {
    if let Some(existing) = conflicts
        .iter_mut()
        .find(|c| c.strip == strip && c.message == message)
    {
        existing.current = current.to_vec();
    } else {
        conflicts.push(Conflict {
            id: Id::new_v4(),
            strip,
            message: message.into(),
            current: current.to_vec(),
        });
    }
}

pub fn replace_outputs(scene: &mut Scene, strip: Id, targets: &[(String, usize, usize)]) {
    // Outside moving a source replaces its whole outgoing mix; keeping aux paths would
    // silently resurrect audio the outside controller did not request.
    scene.routes.retain(|r| r.source != strip);
    for (name, source_channel, target_channel) in targets {
        scene.routes.push(Route {
            id: Id::new_v4(),
            source: strip,
            destination: Destination::Output(name.clone()),
            source_channel: *source_channel,
            target_channel: *target_channel,
            gain: 1.0,
            tap: Tap::Post,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn identical_concurrent_streams_coalesce_into_one_strip_across_restarts() {
        let mut actual = Observation { streams: vec![stream(), stream()], ..Default::default() };
        actual.streams[1].runtime.serial = "43".into();
        let initial = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        assert_eq!(initial.bindings.values().collect::<BTreeSet<_>>().len(), 1);
        for restart in 0..20 {
            actual.streams[0].runtime.serial = format!("{restart}-a");
            actual.streams[1].runtime.serial = format!("{restart}-b");
            let next = reconcile(&initial.scene, &Checkpoint::default(), &actual, &[]);
            assert_eq!(next.scene, initial.scene, "identical streams must share one strip without accumulating");
            assert_eq!(next.bindings.values().collect::<BTreeSet<_>>().len(), 1);
        }
        let mut different = initial.scene.clone();
        let mut second = different.strips[0].clone();
        second.id = Id::new_v4();
        different.strips.push(second.clone());
        replace_outputs(&mut different, second.id, &[("other-device".into(), 0, 0)]);
        actual.streams.truncate(1);
        let next = reconcile(&different, &Checkpoint::default(), &actual, &[]);
        assert_eq!(next.scene.strips.len(), different.strips.len() + 1,
            "different saved routing must not be assigned arbitrarily");
    }
    #[test]
    fn simultaneous_returns_share_their_customized_saved_mix() {
        let mut actual = Observation { streams: vec![stream()], ..Default::default() };
        let mut saved = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]).scene;
        let id = saved.strips[0].id;
        saved.strips[0].gain = 0.2;
        let mut second = stream();
        second.runtime.serial = "43".into();
        actual.streams.push(second);
        let next = reconcile(&saved, &Checkpoint::default(), &actual, &[]);
        assert!(next.conflicts.is_empty());
        assert_eq!(next.scene, saved);
        assert!(next.bindings.values().all(|&bound| bound == id));
        assert_eq!(next.scene.strip(id).unwrap().gain, 0.2);
    }
    #[test]
    fn output_controls_are_adopted_without_erasing_master_settings() {
        let mut actual = Observation::default();
        actual.outputs.push(Output {
            key: "speakers".into(),
            name: "Speakers".into(),
            channels: vec!["FL".into(), "FR".into()],
            volume: 0.4,
            mute: true,
            channel_volumes: vec![0.4, 0.2],
            control_revision: 0,
        });
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let mut saved = first.scene;
        let id = saved.strips[0].id;
        saved
            .edit(Edit::Rename {
                strip: id,
                name: "Desk".into(),
            })
            .unwrap();
        let baseline = Checkpoint {
            observation: actual.clone(),
            bindings: Default::default(),
        };
        saved
            .edit(Edit::Gain {
                strip: id,
                value: 0.7,
            })
            .unwrap();
        assert_eq!(
            reconcile(&saved, &baseline, &actual, &[])
                .scene
                .strip(id)
                .unwrap()
                .gain,
            0.7,
            "unchanged observations must not undo an in-flight edit"
        );
        let mut changed_back = actual.clone();
        changed_back.outputs[0].control_revision += 2;
        assert_eq!(
            reconcile(&saved, &baseline, &changed_back, &[])
                .scene
                .strip(id)
                .unwrap()
                .gain,
            0.4,
            "native edits that return to the same value must still be adopted"
        );
        let absent = reconcile(&saved, &baseline, &Observation::default(), &[]);
        assert_eq!(absent.scene, saved);
        actual.outputs[0].volume = 0.2;
        actual.outputs[0].mute = false;
        let returned = reconcile(&saved, &Checkpoint::default(), &actual, &[]);
        let master = returned.scene.strip(id).unwrap();
        assert_eq!(master.name, "Desk");
        assert_eq!(master.gain, 0.2);
        assert!(!master.mute);
        assert_eq!(returned.scene.strips.iter().filter(|s| s.kind == StripKind::Output).count(), 1);
    }
    fn stream() -> StreamObservation {
        StreamObservation {
            runtime: RuntimeId {
                epoch: "server".into(),
                serial: "42".into(),
            },
            identity: Identity {
                application: "browser".into(),
                name: "audio".into(),
                role: "music".into(),
                channels: vec!["MONO".into()],
            },
            volume: 0.5,
            mute: false,
            targets: vec![("speakers".into(), 0, 0)],
            managed: None,
        }
    }
    #[test]
    fn outside_move_and_volume_are_adopted_idempotently() {
        let mut actual = Observation {
            streams: vec![stream()],
            outputs: vec![],
            ..Default::default()
        };
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let baseline = Checkpoint {
            observation: actual.clone(),
            bindings: first.bindings.clone(),
        };
        actual.outputs.push(Output {
            key: "speakers".into(),
            name: "speakers".into(),
            channels: vec!["MONO".into()],
            volume: 1.0,
            mute: false,
            channel_volumes: vec![1.0],
            control_revision: 0,
        });
        actual.streams[0].targets = vec![("headphones".into(), 0, 0)];
        actual.streams[0].volume = 0.8;
        let changed = reconcile(&first.scene, &baseline, &actual, &[]);
        assert!(changed.conflicts.is_empty());
        assert_eq!(changed.external.values().next().unwrap().0, 0.8);
        assert_eq!(
            changed.scene.routes[0].destination,
            Destination::Output("headphones".into())
        );
        let next = reconcile(
            &changed.scene,
            &Checkpoint {
                observation: actual.clone(),
                bindings: changed.bindings.clone(),
            },
            &actual,
            &[],
        );
        assert_eq!(next.scene, changed.scene);
    }
    #[test]
    fn missing_stream_does_not_delete_intent() {
        let first = reconcile(
            &Scene::default(),
            &Checkpoint::default(),
            &Observation {
                streams: vec![stream()],
                outputs: vec![],
                ..Default::default()
            },
            &[],
        );
        let next = reconcile(
            &first.scene,
            &Checkpoint::default(),
            &Observation::default(),
            &[],
        );
        assert_eq!(first.scene, next.scene);
    }
    #[test]
    fn surviving_stream_disconnect_still_requires_resolution() {
        let mut actual = Observation {
            streams: vec![stream()],
            ..Default::default()
        };
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let baseline = Checkpoint {
            observation: actual.clone(),
            bindings: first.bindings,
        };
        actual.streams[0].targets.clear();
        let next = reconcile(&first.scene, &baseline, &actual, &[]);
        assert_eq!(next.scene, first.scene);
        assert_eq!(next.conflicts.len(), 1);
        assert_eq!(next.conflicts[0].strip, Some(first.scene.strips[0].id));
        assert!(next.conflicts[0].current.is_empty());
    }
    #[test]
    fn recreated_stream_restores_saved_mix_automatically() {
        let actual = Observation {
            streams: vec![stream()],
            outputs: vec![],
            ..Default::default()
        };
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let mut saved = first.scene;
        let id = saved.strips[0].id;
        saved
            .edit(Edit::Gain {
                strip: id,
                value: 0.3,
            })
            .unwrap();
        let baseline = Checkpoint {
            observation: actual.clone(),
            bindings: first.bindings,
        };
        let mut returned = actual.clone();
        returned.streams[0].runtime.serial = "43".into();
        returned.streams[0].targets = vec![("headphones".into(), 0, 0)];
        for checkpoint in [baseline, Checkpoint::default()] {
            let next = reconcile(&saved, &checkpoint, &returned, &[]);
            assert!(next.conflicts.is_empty());
            assert_eq!(next.scene, saved);
            assert_eq!(
                next.bindings[&runtime_key(&returned.streams[0].runtime)],
                id
            );
        }
    }

    #[test]
    fn replacement_and_teardown_keep_shared_strip_without_spurious_disconnect() {
        let mut actual = Observation { streams: vec![stream(), stream()], ..Default::default() };
        actual.streams[1].runtime.serial = "43".into();
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        assert!(first.conflicts.is_empty());
        let shared = first.bindings[&runtime_key(&actual.streams[0].runtime)];
        assert_eq!(first.bindings[&runtime_key(&actual.streams[1].runtime)], shared);
        let baseline = Checkpoint { observation: actual.clone(), bindings: first.bindings.clone() };
        // One sibling briefly unlinking during teardown must not flag a disconnect
        // while another stream on the same strip stays connected.
        let mut teardown = actual.clone();
        teardown.streams[0].targets.clear();
        let tearing = reconcile(&first.scene, &baseline, &teardown, &[]);
        assert!(tearing.conflicts.is_empty());
        // Replacing a sibling still binds both to the same shared strip regardless of order.
        actual.streams[0].runtime.serial = "44".into();
        for streams in [actual.streams.clone(), actual.streams.iter().cloned().rev().collect()] {
            let next = reconcile(&first.scene, &baseline, &Observation { streams, ..actual.clone() }, &[]);
            assert!(next.conflicts.is_empty());
            assert_eq!(next.scene, first.scene);
            assert_eq!(next.bindings[&runtime_key(&actual.streams[0].runtime)], shared);
            assert_eq!(next.bindings[&runtime_key(&actual.streams[1].runtime)], shared);
        }
    }

    #[test]
    fn repeated_seeks_reuse_shared_strip_across_browser_overlaps() {
        let mut actual = Observation { streams: vec![stream()], ..Default::default() };
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let shared = first.bindings[&runtime_key(&actual.streams[0].runtime)];
        let baseline = Checkpoint { observation: actual.clone(), bindings: first.bindings };
        let mut replacement = stream();
        replacement.runtime.serial = "43".into();
        actual.streams.push(replacement);
        let overlap = reconcile(&first.scene, &baseline, &actual, &[]);
        assert!(overlap.conflicts.is_empty());
        assert_eq!(overlap.scene, first.scene, "overlapping identical stream joins the existing strip");
        assert_eq!(overlap.bindings[&runtime_key(&actual.streams[1].runtime)], shared);
        let baseline = Checkpoint { observation: actual.clone(), bindings: overlap.bindings };
        actual.streams.remove(0);
        let alone = reconcile(&overlap.scene, &baseline, &actual, &[]);
        let mut scene = alone.scene;
        scene.strips.iter_mut().find(|s| s.id == shared).unwrap().gain = 0.3;
        let mut checkpoint = Checkpoint { observation: actual.clone(), bindings: alone.bindings };
        for serial in 44..50 {
            actual.streams[0].runtime.serial = serial.to_string();
            let next = reconcile(&scene, &checkpoint, &actual, &[]);
            assert!(next.conflicts.is_empty());
            assert_eq!(next.scene, scene, "seeking must retain the mix without adding strips");
            assert_eq!(next.bindings[&runtime_key(&actual.streams[0].runtime)], shared);
            checkpoint = Checkpoint { observation: actual.clone(), bindings: next.bindings };
        }
    }

    #[test]
    fn ambiguous_return_plays_without_assigning_saved_controls() {
        let actual = Observation { streams: vec![stream()], ..Default::default() };
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let mut saved = first.scene;
        let mut duplicate = saved.strips[0].clone();
        duplicate.id = Id::new_v4();
        duplicate.mute = true;
        saved.strips[0].gain = 0.2;
        saved.strips.push(duplicate);
        let next = reconcile(&saved, &Checkpoint::default(), &actual, &[]);
        assert!(next.conflicts.is_empty());
        let id = next.bindings[&runtime_key(&actual.streams[0].runtime)];
        assert!(saved.strip(id).is_none());
        assert_eq!(next.scene.strip(id).unwrap().gain, 1.0);
        assert!(!next.scene.strip(id).unwrap().mute);
        assert!(next.scene.routes.iter().any(|r| r.source == id));
        for strip in &saved.strips {
            assert_eq!(next.scene.strip(strip.id), Some(strip));
        }
        let mut existing = vec![];
        conflict(&mut existing, Some(id),
            "Returning streams are indistinguishable; saved settings were not assigned", &[]);
        conflict(&mut existing, Some(saved.strips[0].id),
            "Stream is disconnected; preserve current silence until resolved", &[]);
        let recovered = reconcile(&next.scene,
            &Checkpoint { observation: actual.clone(), bindings: next.bindings }, &actual, &existing);
        assert_eq!(recovered.conflicts, existing[1..]);
    }

    #[test]
    fn persisted_recreation_conflicts_are_cleared_without_losing_other_conflicts() {
        let actual = Observation {
            streams: vec![stream()],
            ..Default::default()
        };
        let first = reconcile(&Scene::default(), &Checkpoint::default(), &actual, &[]);
        let id = first.scene.strips[0].id;
        let mut existing = vec![];
        conflict(
            &mut existing,
            Some(id),
            "Stream was recreated; outside routing intent cannot be inferred",
            &actual.streams[0].targets,
        );
        conflict(
            &mut existing,
            Some(id),
            "Stream is disconnected; preserve current silence until resolved",
            &[],
        );
        // Cleanup also works while streams are absent, before they return.
        let next = reconcile(
            &first.scene,
            &Checkpoint::default(),
            &Observation::default(),
            &existing,
        );
        assert_eq!(next.scene, first.scene);
        assert_eq!(next.conflicts, existing[1..]);
    }
}
