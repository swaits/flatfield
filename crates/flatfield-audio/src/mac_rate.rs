/// Restore only a rate this run may have set, so a change from another app
/// while the stream was open is left alone.
fn restore_rate(before: f64, requested: f64, current: f64) -> Option<f64> {
    (before != requested && current == requested).then_some(before)
}

#[cfg(target_os = "macos")]
mod mac {
    use coreaudio::audio_unit::Scope;
    use coreaudio::audio_unit::macos_helpers::{
        get_audio_device_ids, get_audio_device_supports_scope, get_device_name,
    };
    use coreaudio_sys::{
        AudioDeviceID, AudioObjectGetPropertyData, AudioObjectPropertyAddress,
        AudioObjectSetPropertyData, kAudioDevicePropertyNominalSampleRate,
        kAudioObjectPropertyElementMaster, kAudioObjectPropertyScopeGlobal,
    };
    use std::sync::{Mutex, MutexGuard};

    use crate::{AudioError, Result};

    const RATE: AudioObjectPropertyAddress = AudioObjectPropertyAddress {
        mSelector: kAudioDevicePropertyNominalSampleRate,
        mScope: kAudioObjectPropertyScopeGlobal,
        mElement: kAudioObjectPropertyElementMaster,
    };

    fn rate(id: AudioDeviceID) -> Result<f64> {
        let mut value = 0.0_f64;
        let mut size = size_of::<f64>() as u32;
        // The nominal rate property takes one Float64 and has no qualifier.
        let status = unsafe {
            AudioObjectGetPropertyData(
                id,
                &RATE,
                0,
                std::ptr::null(),
                &mut size,
                std::ptr::from_mut(&mut value).cast(),
            )
        };
        if status == 0 && size as usize == size_of::<f64>() && value.is_finite() && value > 0.0 {
            Ok(value)
        } else {
            Err(AudioError::Backend(format!(
                "couldn't read the microphone's sample rate ({status})"
            )))
        }
    }

    pub(crate) struct InputRate {
        id: AudioDeviceID,
        before: f64,
        requested: f64,
        _reservation: MutexGuard<'static, ()>,
    }

    impl InputRate {
        pub(crate) fn save(name: &str, requested: u32) -> Result<Self> {
            static INPUT: Mutex<()> = Mutex::new(());
            let reservation = INPUT.try_lock().map_err(|_| {
                AudioError::Backend("Flatfield is already using a microphone".into())
            })?;
            let ids = get_audio_device_ids().map_err(|e| AudioError::Backend(e.to_string()))?;
            let mut matching = ids.into_iter().filter(|&id| {
                get_device_name(id).is_ok_and(|n| n == name)
                    && get_audio_device_supports_scope(id, Scope::Input).unwrap_or(false)
            });
            let id = matching
                .next()
                .ok_or_else(|| AudioError::DeviceNotFound(name.into()))?;
            if matching.next().is_some() {
                return Err(AudioError::AmbiguousDevice(name.into()));
            }
            Ok(Self {
                id,
                before: rate(id)?,
                requested: f64::from(requested),
                _reservation: reservation,
            })
        }
    }

    impl Drop for InputRate {
        fn drop(&mut self) {
            if let Ok(current) = rate(self.id)
                && let Some(value) = super::restore_rate(self.before, self.requested, current)
            {
                // Match the type and size of the same CoreAudio property read above.
                let status = unsafe {
                    AudioObjectSetPropertyData(
                        self.id,
                        &RATE,
                        0,
                        std::ptr::null(),
                        size_of::<f64>() as u32,
                        std::ptr::from_ref(&value).cast(),
                    )
                };
                if status != 0 {
                    eprintln!("Flatfield couldn't restore the microphone's sample rate ({status})");
                    return;
                }
                // CoreAudio applies a nominal-rate change asynchronously.
                // Keep the input reserved until the change is visible.
                for _ in 0..40 {
                    match rate(self.id) {
                        Ok(current) if current == self.requested => {
                            std::thread::sleep(std::time::Duration::from_millis(25));
                        }
                        _ => return,
                    }
                }
                eprintln!("Flatfield couldn't confirm the microphone's sample rate was restored");
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use mac::InputRate;

#[cfg(test)]
mod tests {
    use super::restore_rate;

    #[test]
    fn put_back_only_the_rate_flatfield_changed() {
        assert_eq!(restore_rate(44_100.0, 48_000.0, 48_000.0), Some(44_100.0));
        assert_eq!(restore_rate(48_000.0, 48_000.0, 48_000.0), None);
        assert_eq!(restore_rate(44_100.0, 48_000.0, 96_000.0), None);
        assert_eq!(restore_rate(44_100.0, 48_000.0, 44_100.0), None);
    }
}
