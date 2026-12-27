use vst3_host::parameters::*;

#[test]
fn test_parameter_creation() {
    let param = Parameter {
        id: 100,
        name: "Volume".to_string(),
        unit: "dB".to_string(),
        value: 0.5,
        min: 0.0,
        max: 1.0,
        default: 0.7,
        step_count: 0,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert_eq!(param.id, 100);
    assert_eq!(param.name, "Volume");
    assert_eq!(param.unit, "dB");
    assert_eq!(param.value, 0.5);
    assert_eq!(param.min, 0.0);
    assert_eq!(param.max, 1.0);
    assert_eq!(param.default, 0.7);
    assert_eq!(param.step_count, 0);
    assert!(param.can_automate);
    assert!(!param.is_read_only);
    assert!(!param.is_bypass);
}

#[test]
fn test_parameter_value_validation() {
    let param = Parameter {
        id: 1,
        name: "Test".to_string(),
        unit: String::new(),
        value: 0.5,
        min: 0.0,
        max: 1.0,
        default: 0.5,
        step_count: 0,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    // Values should be clamped to min/max range
    assert!(param.value >= param.min);
    assert!(param.value <= param.max);
    assert!(param.default >= param.min);
    assert!(param.default <= param.max);
}

#[test]
fn test_parameter_normalization() {
    let param = Parameter {
        id: 1,
        name: "Gain".to_string(),
        unit: "dB".to_string(),
        value: 0.5,
        min: -12.0,
        max: 12.0,
        default: 0.0,
        step_count: 0,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    // Test normalized to plain
    assert_eq!(param.normalized_to_plain(0.0), -12.0);
    assert_eq!(param.normalized_to_plain(0.5), 0.0);
    assert_eq!(param.normalized_to_plain(1.0), 12.0);

    // Test plain to normalized
    assert_eq!(param.plain_to_normalized(-12.0), 0.0);
    assert_eq!(param.plain_to_normalized(0.0), 0.5);
    assert_eq!(param.plain_to_normalized(12.0), 1.0);
}

#[test]
fn test_parameter_formatting() {
    // Continuous parameter
    let gain = Parameter {
        id: 1,
        name: "Gain".to_string(),
        unit: "dB".to_string(),
        value: 0.5,
        min: -12.0,
        max: 12.0,
        default: 0.0,
        step_count: 0,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert_eq!(gain.format_value(0.5), "0.000 dB");

    // Boolean parameter
    let bypass = Parameter {
        id: 2,
        name: "Bypass".to_string(),
        unit: String::new(),
        value: 0.0,
        min: 0.0,
        max: 1.0,
        default: 0.0,
        // A toggle is VST3 stepCount 1 (one gap, two states), not 2.
        step_count: 1,
        can_automate: false,
        is_read_only: false,
        is_bypass: true,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert_eq!(bypass.format_value(0.0), "Off");
    assert_eq!(bypass.format_value(1.0), "On");
}

#[test]
fn test_parameter_types() {
    // Continuous parameter
    let continuous = Parameter {
        id: 1,
        name: "Volume".to_string(),
        unit: "%".to_string(),
        value: 0.5,
        min: 0.0,
        max: 100.0,
        default: 75.0,
        step_count: 0,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert!(!continuous.is_discrete());
    assert!(!continuous.is_boolean());

    // Discrete parameter
    let discrete = Parameter {
        id: 2,
        name: "Mode".to_string(),
        unit: String::new(),
        value: 0.0,
        min: 0.0,
        max: 3.0,
        default: 0.0,
        step_count: 4,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert!(discrete.is_discrete());
    assert!(!discrete.is_boolean());

    // Boolean parameter. VST3 `stepCount` counts the gaps between values, not the values, so a
    // two-state toggle is 1 — NOT 2. (2 means three values; see the three-way case below and
    // `test-plugin`'s Waveform parameter, which sets `stepCount = 2` for Sine/Saw/Super Saw.)
    let boolean = Parameter {
        id: 3,
        name: "Enable".to_string(),
        unit: String::new(),
        value: 1.0,
        min: 0.0,
        max: 1.0,
        default: 0.0,
        step_count: 1,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert!(boolean.is_discrete());
    assert!(boolean.is_boolean());

    // A three-value list is stepped but not boolean — the case that used to be misreported as a
    // toggle, making its third value unreachable through `format_value`.
    let three_way = Parameter {
        step_count: 2,
        ..boolean.clone()
    };
    assert!(three_way.is_discrete());
    assert!(!three_way.is_boolean());
    assert_eq!(three_way.step_index(0.0), Some(0));
    assert_eq!(three_way.step_index(0.5), Some(1));
    assert_eq!(three_way.step_index(1.0), Some(2));
    assert_eq!(three_way.format_value(1.0), "2");
}

#[test]
fn discrete_parameters_use_vst3_list_boundaries() {
    let parameter = Parameter {
        id: 9,
        name: "Three-way".to_string(),
        unit: String::new(),
        value: 0.0,
        min: 0.0,
        max: 1.0,
        default: 0.0,
        step_count: 2,
        can_automate: true,
        is_read_only: false,
        is_bypass: false,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert_eq!(parameter.step_index(0.0), Some(0));
    assert_eq!(parameter.step_index(1.0 / 3.0 - f64::EPSILON), Some(0));
    assert_eq!(parameter.step_index(1.0 / 3.0), Some(1));
    assert_eq!(parameter.step_index(2.0 / 3.0 - f64::EPSILON), Some(1));
    assert_eq!(parameter.step_index(2.0 / 3.0), Some(2));
    assert_eq!(parameter.step_index(1.0), Some(2));
}

#[test]
fn test_parameter_change() {
    let change = ParameterChange {
        id: 42,
        value: 0.75,
        sample_offset: 128,
    };

    assert_eq!(change.id, 42);
    assert_eq!(change.value, 0.75);
    assert_eq!(change.sample_offset, 128);
}

#[test]
fn test_parameter_automation_basic() {
    let automation = ParameterAutomation::new()
        .add_point(0.0, 0.0)
        .add_point(1.0, 1.0)
        .add_point(2.0, 0.5);

    assert_eq!(automation.points.len(), 3);
    assert!(!automation.looping);

    // Test interpolation
    assert_eq!(automation.value_at_time(0.0), Some(0.0));
    assert_eq!(automation.value_at_time(1.0), Some(1.0));
    assert_eq!(automation.value_at_time(2.0), Some(0.5));

    // Test linear interpolation between points
    let mid_value = automation.value_at_time(0.5).unwrap();
    assert!((mid_value - 0.5).abs() < 0.001);
}

#[test]
fn test_parameter_automation_curves() {
    // Test different curve types
    let linear = ParameterAutomation::new()
        .add_point(0.0, 0.0)
        .add_point(1.0, 1.0)
        .with_curve(AutomationCurve::Linear);

    let exponential = ParameterAutomation::new()
        .add_point(0.0, 0.0)
        .add_point(1.0, 1.0)
        .with_curve(AutomationCurve::Exponential);

    let step = ParameterAutomation::new()
        .add_point(0.0, 0.0)
        .add_point(1.0, 1.0)
        .with_curve(AutomationCurve::Step);

    // Linear should be 0.5 at midpoint
    assert_eq!(linear.value_at_time(0.5), Some(0.5));

    // Exponential should be less than 0.5 at midpoint
    let exp_mid = exponential.value_at_time(0.5).unwrap();
    assert!(exp_mid < 0.5);
    assert!(exp_mid > 0.0);

    // Step should remain at first value
    assert_eq!(step.value_at_time(0.5), Some(0.0));
    assert_eq!(step.value_at_time(0.99), Some(0.0));
}

#[test]
fn test_parameter_automation_looping() {
    let automation = ParameterAutomation::new()
        .add_point(0.0, 0.0)
        .add_point(1.0, 1.0)
        .add_point(2.0, 0.0)
        .with_loop(true);

    assert!(automation.looping);

    // Test looping behavior
    assert_eq!(automation.value_at_time(0.0), Some(0.0));
    assert_eq!(automation.value_at_time(2.0), Some(0.0));
    assert_eq!(automation.value_at_time(4.0), Some(0.0)); // Should loop back
    assert_eq!(automation.value_at_time(3.0), Some(1.0)); // 3.0 % 2.0 = 1.0
}

#[test]
fn test_bypass_parameter() {
    let bypass = Parameter {
        id: 0,
        name: "Bypass".to_string(),
        unit: String::new(),
        value: 0.0,
        min: 0.0,
        max: 1.0,
        default: 0.0,
        // A toggle is VST3 stepCount 1 (one gap, two states), not 2.
        step_count: 1,
        can_automate: false,
        is_read_only: false,
        is_bypass: true,
        is_list: false,
        flags: 0,
        unit_id: 0,
    };

    assert!(bypass.is_bypass);
    assert!(!bypass.can_automate);
    assert!(bypass.is_boolean());
    assert_eq!(bypass.format_value(0.0), "Off");
    assert_eq!(bypass.format_value(1.0), "On");
}

#[test]
fn automation_points_for_block_samples_sub_block() {
    // Linear ramp 0.0 -> 1.0 over 1 second.
    let auto = ParameterAutomation::new()
        .add_point(0.0, 0.0)
        .add_point(1.0, 1.0)
        .with_curve(AutomationCurve::Linear);

    // A 512-frame block starting at t=0, at 512 Hz so 1 frame = 1/512 s, with 4 sub-points.
    let pts = auto.points_for_block(0.0, 512, 512.0, 4);
    let offsets: Vec<i32> = pts.iter().map(|(o, _)| *o).collect();
    assert_eq!(offsets, vec![0, 128, 256, 384]);
    // Values track the ramp: t = offset/512 → value == t.
    for (offset, value) in pts {
        let expected = offset as f64 / 512.0;
        assert!(
            (value - expected).abs() < 1e-9,
            "at offset {offset}: {value} vs {expected}"
        );
    }

    // points_per_block = 1 → a single block-start value.
    let one = auto.points_for_block(0.25, 512, 512.0, 1);
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].0, 0);
    assert!((one[0].1 - 0.25).abs() < 1e-9);

    // Empty automation yields nothing.
    assert!(ParameterAutomation::new()
        .points_for_block(0.0, 512, 512.0, 4)
        .is_empty());
}

#[test]
fn list_flag_is_independent_of_step_count_and_does_not_alter_normalization() {
    let stepped_not_list = Parameter {
        id: 10,
        name: "Octave".to_string(),
        step_count: 3,
        is_list: false,
        ..Default::default()
    };
    let list_param = Parameter {
        id: 11,
        name: "Waveform".to_string(),
        step_count: 3,
        is_list: true,
        ..Default::default()
    };

    assert!(!stepped_not_list.is_list);
    assert!(list_param.is_list);
    assert!(stepped_not_list.is_discrete());
    assert!(list_param.is_discrete());
    // Normalization and discrete step mapping are identical regardless of `is_list`.
    for v in [0.0, 0.25, 0.5, 0.75, 1.0] {
        assert_eq!(stepped_not_list.step_index(v), list_param.step_index(v));
        assert_eq!(
            stepped_not_list.normalized_to_plain(v),
            list_param.normalized_to_plain(v)
        );
        assert_eq!(
            stepped_not_list.plain_to_normalized(v),
            list_param.plain_to_normalized(v)
        );
    }

    // Older serialized JSON lacking `is_list` still deserializes cleanly as `false`.
    let legacy_json = r#"{
        "id": 12,
        "name": "Legacy",
        "value": 0.5,
        "min": 0.0,
        "max": 1.0,
        "default": 0.5,
        "unit": "",
        "step_count": 2,
        "can_automate": true,
        "is_read_only": false,
        "is_bypass": false,
        "flags": 1
    }"#;
    let decoded: Parameter = serde_json::from_str(legacy_json).expect("legacy parameter JSON");
    assert!(!decoded.is_list);
    assert_eq!(decoded.unit_id, 0);
}

#[test]
fn parameter_change_constructors_tuple_conversion_and_mirror_types() {
    let a = ParameterChange::new(5, 0.42, 16);
    let b: ParameterChange = (5, 0.42, 16).into();
    assert_eq!(a, b);
    assert_eq!(
        ParameterChange::at_block_start(5, 0.42),
        ParameterChange::new(5, 0.42, 0)
    );
    const {
        assert!(MAX_PARAMETER_BATCH_SIZE >= 1024);
    }

    let entry = ParameterMirrorEntry {
        id: 5,
        value: 0.42,
        source: ParameterFeedbackSource::ProcessorOutput,
        restore_revision: 2,
        generation: 7,
    };
    assert_eq!(entry.source, ParameterFeedbackSource::ProcessorOutput);
    assert_eq!(ParameterMirrorStats::default().restore_revision, 0);
}
