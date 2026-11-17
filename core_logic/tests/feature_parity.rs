//! Python/Rust frontend parity fixture.
//!
//! `features_parity.i16` is a deterministic 1 s probe; the expected int8 PCEN
//! matrix was exported by `tools/train_kws.py::features`. Numpy's FFT and the
//! firmware's radix-2 FFT use different float summation orders, so the last
//! quantisation bit can differ. The fixture asserts the same shape and allows
//! at most 1 LSB in isolated cells.

use core_logic::kws::{FeatureExtractor, FeatureFrame};

const FIXTURE: &[u8] = include_bytes!("fixtures/features_parity.i16");
const EXPECTED: &str = include_str!("fixtures/features_parity.txt");

#[test]
fn python_and_rust_pcen_features_agree() {
    let samples: Vec<i16> = FIXTURE
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let expected: Vec<Vec<i8>> = EXPECTED
        .lines()
        .map(|line| {
            line.split_whitespace()
                .map(|value| value.parse::<i8>().unwrap())
                .collect()
        })
        .collect();

    let mut extractor = FeatureExtractor::new(0.0);
    let mut frames = vec![FeatureFrame::silent(); expected.len() + 8];
    let count = extractor.push_samples(&samples, &mut frames);

    assert_eq!(count, expected.len(), "frame count changed");
    let mut differing = 0usize;
    let mut worst = 0i16;
    for (index, (actual, wanted)) in frames[..count].iter().zip(&expected).enumerate() {
        assert_eq!(actual.mel.len(), wanted.len(), "row {index} width");
        for (band, (&actual, &wanted)) in actual.mel.iter().zip(wanted).enumerate() {
            let delta = (i16::from(actual) - i16::from(wanted)).abs();
            if delta != 0 {
                differing += 1;
                worst = worst.max(delta);
                assert!(
                    delta <= 1,
                    "frame {index} band {band}: rust={actual} python={wanted}"
                );
            }
        }
    }
    let total = count * expected[0].len();
    assert!(
        differing * 100 <= total,
        "too many quantisation mismatches: {differing}/{total}, worst={worst}"
    );
}
