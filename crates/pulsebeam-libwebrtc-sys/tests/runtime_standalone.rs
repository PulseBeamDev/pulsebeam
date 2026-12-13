//! One standalone application procedure, without a PeerConnectionFactory.
use pulsebeam_webrtc_sys::*;
use std::time::Duration;

#[derive(Debug, PartialEq)]
struct GainObservation {
    configuration: AudioProcessorConfig,
    status: i32,
    input: Vec<i16>,
    output: Vec<i16>,
}

#[derive(Debug, PartialEq)]
struct Observation {
    processed: Vec<i16>,
    encoded: Vec<u8>,
    decoded: Vec<i16>,
    gain_initialization_status: i32,
    active_processing: Vec<GainObservation>,
}

fn application<R: SessionRuntime>(runtime: R) -> Observation {
    let mut factory = runtime.environment_factory().unwrap();
    factory
        .set_field_trials(FieldTrials::parse("StandaloneConstruction/Enabled/").unwrap())
        .unwrap();
    let environment = runtime.create_environment(&factory).unwrap();
    assert_eq!(
        environment.field_trials().lookup("StandaloneConstruction"),
        "Enabled"
    );
    // The native products retain the selected context, not this configuring owner.
    drop(factory);

    let mut processor =
        AudioProcessingModule::builtin(&environment, AudioProcessingConfig::default()).unwrap();
    assert_eq!(processor.initialize().unwrap(), AudioProcessingStatus::OK);
    let mut gain_config = AudioProcessorConfig::default();
    gain_config.pre_amplifier.enabled = true;
    gain_config.pre_amplifier.fixed_gain_factor = 2.0;
    gain_config.capture_level_adjustment.enabled = true;
    gain_config.capture_level_adjustment.pre_gain_factor = 3.0;
    gain_config.capture_level_adjustment.post_gain_factor = 0.5;
    let mut gain_processor =
        AudioProcessingModule::builtin_with_config(&environment, &gain_config).unwrap();
    let format = SdpAudioFormat::new(b"PCMU".to_vec(), 8000, 1);
    let encoder = AudioEncoderFactory::builtin()
        .unwrap()
        .create(
            &environment,
            &format,
            &AudioEncoderOptions {
                payload_type: 0,
                ..Default::default()
            },
        )
        .unwrap()
        .expect("native PCMU encoder");
    let decoder = AudioDecoderFactory::builtin()
        .unwrap()
        .create(&environment, &format)
        .unwrap()
        .expect("native PCMU decoder");
    drop(environment);

    // Both processing and live replacement use the same native product after
    // the configuring factory and original environment have been released.
    let gain_initialization_status = gain_processor.initialize().unwrap();
    assert_eq!(gain_initialization_status, AudioProcessingStatus::OK);
    let mut active_processing = Vec::new();
    for (pre_gain, expected) in [(3.0, 3000), (2.0, 2000)] {
        if pre_gain != gain_config.capture_level_adjustment.pre_gain_factor {
            gain_config.capture_level_adjustment.pre_gain_factor = pre_gain;
            gain_processor.apply_config(&gain_config).unwrap();
        }
        let configuration = gain_processor.configuration();
        assert_eq!(configuration, gain_config);
        let input = vec![1000; 169];
        let mut output = input.clone();
        let status = gain_processor
            .process_interleaved(
                AudioProcessingStream {
                    sample_rate_hz: 16000,
                    channels: 1,
                },
                &mut output,
            )
            .unwrap();
        assert_eq!(status, AudioProcessingStatus::OK);
        assert_eq!(&output[..160], &[expected; 160]);
        assert_eq!(&output[160..], &input[160..], "caller tail is untouched");
        active_processing.push(GainObservation {
            configuration,
            status: status.0,
            input,
            output,
        });
    }

    let mut processed: Vec<i16> = (0..80).map(|i| (i * 173 - 6800) as i16).collect();
    assert_eq!(
        processor
            .process_interleaved(
                AudioProcessingStream {
                    sample_rate_hz: 8000,
                    channels: 1
                },
                &mut processed,
            )
            .unwrap(),
        AudioProcessingStatus::OK
    );

    let mut encoded = Vec::new();
    let mut decoded = Vec::new();
    for block in 0..encoder.maximum_frames_in_packet() {
        let packet = encoder.encode((block * 80) as u32, &processed).unwrap();
        if packet.bytes.is_empty() {
            continue;
        }
        for frame in decoder.parse_payload(packet.bytes.clone(), 0).unwrap() {
            decoded.extend(frame.frame.unwrap().decode().unwrap().unwrap().samples);
        }
        encoded.extend(packet.bytes);
    }
    assert!(!encoded.is_empty());
    assert!(!decoded.is_empty());
    assert!(decoded.iter().any(|&sample| sample != 0));
    Observation {
        processed,
        encoded,
        decoded,
        gain_initialization_status: gain_initialization_status.0,
        active_processing,
    }
}

#[test]
fn same_standalone_procedure_uses_native_processing_and_codecs() {
    let real = application(ThreadedRuntime);
    for _ in 0..2 {
        eprintln!("CONTROLLED_MEDIA_BEGIN");
        let world = ControlledWorld::acquire(1001, Duration::from_secs(7)).unwrap();
        let managed = application(world.runtime().unwrap());
        assert_eq!(managed, real);
        assert_eq!(world.now(), Duration::from_secs(7));
        // Retire the final context/products without advancing virtual time.
        drop(world);
        eprintln!("CONTROLLED_MEDIA_END");
    }
}

#[test]
fn failed_standalone_configuration_does_not_poison_runtime_authority() {
    let world = ControlledWorld::acquire(1002, Duration::from_secs(7)).unwrap();
    let runtime = world.runtime().unwrap();
    let mut closed = runtime.environment_factory().unwrap();
    closed.close();
    assert_eq!(
        runtime.create_environment(&closed).err(),
        Some(BuildEnvironmentError::Closed)
    );
    let factory = runtime.environment_factory().unwrap();
    let environment = runtime.create_environment(&factory).unwrap();
    assert_eq!(environment.now(), world.now());
    drop(environment);
    drop(factory);
    drop(runtime);
    drop(world);
    let next = ControlledWorld::acquire(1003, Duration::from_secs(9)).unwrap();
    assert_eq!(next.now(), Duration::from_secs(9));
}
