//! Расшифровка писем S/MIME ключом пользователя (docs/obkatka.md п. 53, этап 4). Зашифрованное
//! письмо открывает тот, у кого в хранилище сертификатов Windows («Личное») лежит сертификат
//! получателя с закрытым ключом. Ключ никуда не достаётся: расшифровывает сама система. Вопросов
//! пользователю она при этом не задаёт — ключ под паролем или на карте, которому нужен ввод, для
//! фоновой работы считается отсутствующим, и письмо остаётся закрытым.
//!
//! Разбираются получатели, которым ключ письма передан шифрованием RSA (так шифруют почтовые
//! программы); обмен ключами по эллиптическим кривым не поддержан.

/// Расшифровать конверт CMS; `None` — подходящего ключа в системе нет.
pub(crate) fn decrypt(blob: &[u8]) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        win::decrypt(blob)
    }
    #[cfg(not(windows))]
    {
        let _ = blob;
        None
    }
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    use windows::core::{w, BOOL};
    use windows::Win32::Security::Cryptography::{
        CertCloseStore, CertFreeCertificateContext, CertGetSubjectCertificateFromStore, CertOpenSystemStoreW, CryptAcquireCertificatePrivateKey, CryptMsgClose, CryptMsgControl, CryptMsgGetParam, CryptMsgOpenToDecode, CryptMsgUpdate, CryptReleaseContext,
        NCryptFreeObject, CERT_CONTEXT, CERT_KEY_SPEC, CERT_NCRYPT_KEY_SPEC, CERT_QUERY_ENCODING_TYPE, CMSG_CONTENT_PARAM, CMSG_CTRL_DECRYPT, CMSG_CTRL_DECRYPT_PARA, CMSG_CTRL_DECRYPT_PARA_0, CMSG_ENVELOPED, CMSG_RECIPIENT_COUNT_PARAM,
        CMSG_RECIPIENT_INFO_PARAM, CMSG_TYPE_PARAM, CRYPT_ACQUIRE_ALLOW_NCRYPT_KEY_FLAG, CRYPT_ACQUIRE_CACHE_FLAG, CRYPT_ACQUIRE_SILENT_FLAG, HCERTSTORE, HCRYPTPROV_OR_NCRYPT_KEY_HANDLE, NCRYPT_HANDLE, PKCS_7_ASN_ENCODING, X509_ASN_ENCODING,
    };

    const ENCODING: CERT_QUERY_ENCODING_TYPE = CERT_QUERY_ENCODING_TYPE(X509_ASN_ENCODING.0 | PKCS_7_ASN_ENCODING.0);
    /// Больше получателей у письма не перебирается.
    const RECIPIENTS_MAX: u32 = 200;

    /// Сообщение CMS, открытое для разбора; закрывается само.
    struct Message(*mut c_void);

    impl Drop for Message {
        fn drop(&mut self) {
            // SAFETY: указатель получен от `CryptMsgOpenToDecode` и закрывается один раз.
            unsafe {
                let _ = CryptMsgClose(Some(self.0));
            }
        }
    }

    impl Message {
        /// Параметр сообщения целиком. Буфер выровнен под структуры с указателями: система кладёт
        /// их в него вместе с данными, на которые они ссылаются. Второе значение — длина в байтах.
        fn param(&self, kind: u32, index: u32) -> Option<(Vec<u64>, usize)> {
            let mut len = 0u32;
            // SAFETY: первый вызов узнаёт размер, второй пишет в буфер не меньше этого размера.
            unsafe {
                CryptMsgGetParam(self.0, kind, index, None, &mut len).ok()?;
                let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
                CryptMsgGetParam(self.0, kind, index, Some(buf.as_mut_ptr().cast()), &mut len).ok()?;
                Some((buf, len as usize))
            }
        }

        /// Параметр-число (`DWORD`).
        fn number(&self, kind: u32) -> Option<u32> {
            self.param(kind, 0).map(|(buf, _)| buf[0] as u32)
        }
    }

    /// Сертификат из хранилища; освобождается сам.
    struct Cert(*const CERT_CONTEXT);

    impl Drop for Cert {
        fn drop(&mut self) {
            // SAFETY: сертификат получен от `CertGetSubjectCertificateFromStore` и освобождается один раз.
            unsafe {
                let _ = CertFreeCertificateContext(Some(self.0));
            }
        }
    }

    /// Закрытый ключ сертификата; освобождается сам, если система велела его освободить.
    struct Key {
        handle: HCRYPTPROV_OR_NCRYPT_KEY_HANDLE,
        spec: CERT_KEY_SPEC,
        owned: bool,
    }

    impl Key {
        /// Ключ сертификата — без вопросов пользователю: ключ, которому нужен ввод, не берётся.
        /// Берётся и ключ, уже закреплённый за сертификатом (`CRYPT_ACQUIRE_CACHE_FLAG`): у ключа,
        /// живущего только в памяти, другого пути к нему нет. Такой ключ принадлежит сертификату и
        /// освобождается вместе с ним.
        fn of(cert: &Cert) -> Option<Self> {
            let mut handle = HCRYPTPROV_OR_NCRYPT_KEY_HANDLE::default();
            let mut spec = CERT_KEY_SPEC::default();
            let mut owned = BOOL::default();
            // SAFETY: сертификат жив на время вызова, выходные значения — свои переменные.
            unsafe { CryptAcquireCertificatePrivateKey(cert.0, CRYPT_ACQUIRE_CACHE_FLAG | CRYPT_ACQUIRE_ALLOW_NCRYPT_KEY_FLAG | CRYPT_ACQUIRE_SILENT_FLAG, None, &mut handle, Some(&mut spec), Some(&mut owned)).ok()? };
            Some(Self { handle, spec, owned: owned.as_bool() })
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            if !self.owned {
                return;
            }
            // SAFETY: ключ получен от `CryptAcquireCertificatePrivateKey` и освобождается один раз —
            // тем способом, каким он выдан.
            unsafe {
                if self.spec == CERT_NCRYPT_KEY_SPEC {
                    let _ = NCryptFreeObject(NCRYPT_HANDLE(self.handle.0));
                } else {
                    let _ = CryptReleaseContext(self.handle.0, 0);
                }
            }
        }
    }

    /// Расшифровать ключом одного из сертификатов в `stores`: у письма перебираются получатели, и
    /// для каждого в хранилищах ищется его сертификат с закрытым ключом.
    pub(super) fn decrypt_in(stores: &[HCERTSTORE], blob: &[u8]) -> Option<Vec<u8>> {
        // SAFETY: сообщение, сертификаты и ключи живут до конца своих вызовов и закрываются здесь.
        unsafe {
            let message = Message(CryptMsgOpenToDecode(ENCODING.0, 0, 0, None, None, None));
            if message.0.is_null() {
                return None;
            }
            CryptMsgUpdate(message.0, Some(blob), true).ok()?;
            if message.number(CMSG_TYPE_PARAM)? != CMSG_ENVELOPED.0 {
                return None;
            }
            for index in 0..message.number(CMSG_RECIPIENT_COUNT_PARAM)?.min(RECIPIENTS_MAX) {
                // Получатель назван издателем и номером своего сертификата.
                let Some((recipient, _)) = message.param(CMSG_RECIPIENT_INFO_PARAM, index) else { continue };
                for store in stores {
                    let cert = CertGetSubjectCertificateFromStore(*store, ENCODING, recipient.as_ptr().cast());
                    if cert.is_null() {
                        continue;
                    }
                    // Сертификат жив, пока работает ключ: ключ может быть закреплён за ним.
                    let cert = Cert(cert);
                    let Some(key) = Key::of(&cert) else { continue };
                    let para = CMSG_CTRL_DECRYPT_PARA { cbSize: size_of::<CMSG_CTRL_DECRYPT_PARA>() as u32, Anonymous: CMSG_CTRL_DECRYPT_PARA_0 { hCryptProv: key.handle.0 }, dwKeySpec: key.spec.0, dwRecipientIndex: index };
                    match CryptMsgControl(message.0, 0, CMSG_CTRL_DECRYPT, Some((&raw const para).cast())) {
                        Ok(()) => {
                            let (content, len) = message.param(CMSG_CONTENT_PARAM, 0)?;
                            return Some(std::slice::from_raw_parts(content.as_ptr().cast::<u8>(), len).to_vec());
                        }
                        Err(e) => tracing::debug!(error = %e, "письмо S/MIME этим ключом не расшифровано"),
                    }
                }
            }
            None
        }
    }

    pub(super) fn decrypt(blob: &[u8]) -> Option<Vec<u8>> {
        // SAFETY: хранилище «Личное» текущего пользователя открывается на чтение и закрывается здесь.
        unsafe {
            let store = CertOpenSystemStoreW(None, w!("MY")).ok()?;
            let out = decrypt_in(&[store], blob);
            let _ = CertCloseStore(Some(store), 0);
            out
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows::core::HSTRING;
        use windows::Win32::Security::Cryptography::{PFXImportCertStore, CRYPT_INTEGER_BLOB, PKCS12_ALWAYS_CNG_KSP, PKCS12_NO_PERSIST_KEY};

        #[test]
        fn not_an_envelope_is_not_decrypted() {
            assert!(decrypt(b"not an envelope").is_none());
            assert!(decrypt(&[]).is_none());
            // Конверт без получателей и подписанное письмо — тоже нет.
            assert!(decrypt(&aiowa_extract::samples::enveloped()).is_none());
            assert!(decrypt(&aiowa_extract::samples::signed(b"text")).is_none());
        }

        /// Проверка на настоящем ключе (не в CI):
        /// `cargo test -p aiowa-desktop live_smime_decrypt -- --ignored --nocapture`.
        /// `AIOWA_LIVE_PFX` — файл PKCS#12 с проверочным ключом, `AIOWA_LIVE_PFX_PASSWORD` — его
        /// пароль, `AIOWA_LIVE_P7M` — письмо, зашифрованное для этого ключа. Ключ берётся из файла в
        /// память и в хранилище Windows не попадает. Печатаются только размеры и признаки.
        #[test]
        #[ignore]
        fn live_smime_decrypt() {
            let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
            let (Some(pfx), Some(p7m)) = (var("AIOWA_LIVE_PFX"), var("AIOWA_LIVE_P7M")) else {
                eprintln!("нужны AIOWA_LIVE_PFX и AIOWA_LIVE_P7M");
                return;
            };
            let mut key = std::fs::read(pfx).expect("файл ключа читается");
            let sealed = std::fs::read(p7m).expect("письмо читается");
            let password = HSTRING::from(var("AIOWA_LIVE_PFX_PASSWORD").unwrap_or_default());
            // SAFETY: хранилище создаётся из своего буфера и закрывается здесь же.
            let opened = unsafe {
                let blob = CRYPT_INTEGER_BLOB { cbData: key.len() as u32, pbData: key.as_mut_ptr() };
                // Ключ остаётся в памяти только у поставщика CNG: оба признака нужны вместе.
                let store = PFXImportCertStore(&blob, &password, PKCS12_NO_PERSIST_KEY | PKCS12_ALWAYS_CNG_KSP).expect("ключ из файла принят");
                let decrypt = |blob: &[u8]| decrypt_in(&[store], blob);
                let letter = aiowa_extract::read_letter(&sealed, &decrypt).expect("письмо разобрано");
                let _ = CertCloseStore(Some(store), 0);
                letter
            };
            eprintln!("зашифровано {}, закрыто {}, подписано {}, текст {} симв., вложений {}", opened.encrypted, opened.locked, opened.signed, opened.message.text.as_deref().map(|t| t.chars().count()).unwrap_or(0), opened.message.attachments.len());
            assert!(opened.encrypted && !opened.locked);
            // Без ключа то же письмо остаётся закрытым.
            let closed = aiowa_extract::read_letter(&sealed, &aiowa_extract::no_key).unwrap();
            assert!(closed.encrypted && closed.locked);
        }
    }
}
