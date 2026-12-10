// Copyright (C) 2020 O.S. Systems Sofware LTDA
//
// SPDX-License-Identifier: Apache-2.0

use super::{
    CallbackReporter, Result, State, StateChangeImpl, Validation,
    machine::{self, Context},
    validation,
};
use crate::{
    firmware::installation_set,
    update_package::{Signature, UpdatePackage, UpdatePackageExt},
    utils::log::LogContent,
};
use slog_scope::{debug, error, info};
use std::{
    fs,
    io::{self, Seek, SeekFrom},
    path::PathBuf,
    str,
};

#[derive(Debug)]
pub(super) struct PrepareLocalInstall {
    pub(super) update_file: PathBuf,
}

impl CallbackReporter for PrepareLocalInstall {}

impl StateChangeImpl for PrepareLocalInstall {
    fn name(&self) -> &'static str {
        "prepare_local_install"
    }

    async fn handle(self, context: &mut Context) -> Result<(State, machine::StepTransition)> {
        info!("installing local package: {:?}", self.update_file);
        let dest_path = context.settings.update.download_dir.clone();
        std::fs::create_dir_all(&dest_path).log_error_msg("unable to create download dir")?;

        let mut metadata = Vec::with_capacity(1024);
        let mut source = fs::File::open(self.update_file).log_error_msg("unable to open uhupkg")?;
        compress_tools::uncompress_archive_file(&mut source, &mut metadata, "metadata")
            .log_error_msg("failed to uncompress metadata from uhupkg")?;
        let update_package =
            UpdatePackage::parse(&metadata).log_error_msg("failed to parse extracted metadata")?;
        debug!("successfuly uncompressed metadata file");

        let sign = {
            let mut sign = Vec::with_capacity(512);
            source
                .seek(SeekFrom::Start(0))
                .log_error_msg("failed to seek uhupkg back to the start")?;
            match compress_tools::uncompress_archive_file(&mut source, &mut sign, "signature") {
                Ok(_) => {
                    let sign = Signature::from_base64_str(
                        str::from_utf8(&sign)
                            .log_error_msg("failed to parse utf8 from signature")?,
                    )
                    .log_error_msg("failed to parse base64 from signature")?;
                    Some(sign)
                }
                Err(compress_tools::Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                    error!("package does not contain a signature file");
                    return Err(super::TransitionError::SignatureNotFound);
                }
                Err(e) => return Err(e.into()),
            }
        };

        // Validate the package before writing any of its objects: the object
        // sha256sum is used as the output file name.
        validation::validate_signature(context, &update_package, sign.as_ref())?;
        update_package
            .validate_object_sha256sums()
            .log_error_msg("uhupkg has an invalid object sha256sum")?;

        for object in update_package
            .objects(
                installation_set::active()
                    .log_error_msg("failed to get active installation set")?,
            )
            .iter()
            // We ignore object's allow_remote_install property since we are doing
            // a local install and hence offline update is implied
            .map(crate::object::Info::sha256sum)
        {
            source.seek(SeekFrom::Start(0)).log_error_msg("failed to seek uhupkg to the start")?;

            let mut target = fs::File::create(dest_path.join(object))
                .log_error_msg("failed to create output file for object")?;
            compress_tools::uncompress_archive_file(&mut source, &mut target, object)
                .log_error_msg("failed to uncompress object")?;
        }

        update_package
            .clear_unrelated_files(
                &dest_path,
                installation_set::inactive()
                    .log_error_msg("failed to get inactive installation set")?,
                &context.settings,
            )
            .log_error_msg("unable to cleanup unrequired files from download dir")?;

        info!(
            "update package extracted: {} ({})",
            update_package.version(),
            update_package.package_uid()
        );
        Ok((
            State::Validation(Validation {
                package: update_package,
                sign,
                require_download: false,
            }),
            machine::StepTransition::Immediate,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        states::TransitionError,
        update_package::{
            self,
            tests::{OBJECT, SHA256SUM, get_update_json},
        },
    };
    use openssl::{hash::MessageDigest, pkey::PKey, rsa::Rsa, sign::Signer};
    use std::path::Path;

    /// Returns one ustar entry: its header, then `data` padded to 512 bytes.
    fn ustar_entry(name: &str, data: &[u8]) -> Vec<u8> {
        let mut header = [0_u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = b'0';
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());

        let padding = data.len().next_multiple_of(512) - data.len();
        [&header[..], data, &vec![0; padding]].concat()
    }

    /// Writes a ustar archive with `entries`, in the same layout as an uhupkg.
    fn write_uhupkg(path: &Path, entries: &[(&str, &[u8])]) {
        let archive: Vec<u8> = entries
            .iter()
            .flat_map(|(name, data)| ustar_entry(name, data))
            .chain([0; 1024])
            .collect();
        fs::write(path, archive).unwrap();
    }

    fn sign(key: &PKey<openssl::pkey::Private>, data: &[u8]) -> Vec<u8> {
        let mut signer = Signer::new(MessageDigest::sha256(), key).unwrap();
        openssl::base64::encode_block(&signer.sign_oneshot_to_vec(data).unwrap()).into_bytes()
    }

    /// Installs a key pair on the device and returns the private key.
    fn install_pub_key(context: &mut Context, dir: &Path) -> PKey<openssl::pkey::Private> {
        let key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();
        let pub_key = dir.join("key.pub");
        fs::write(&pub_key, key.public_key_to_pem().unwrap()).unwrap();
        context.firmware.pub_key = Some(pub_key);
        key
    }

    async fn run(context: &mut Context, update_file: PathBuf) -> Result<State> {
        State::PrepareLocalInstall(PrepareLocalInstall { update_file })
            .move_to_next_state(context)
            .await
            .map(|(state, _)| state)
    }

    #[tokio::test]
    async fn signed_package() {
        let setup = crate::tests::TestEnvironment::build().finish();
        let mut context = setup.gen_context();
        let dir = tempfile::tempdir().unwrap();
        let key = install_pub_key(&mut context, dir.path());

        let metadata = get_update_json(SHA256SUM).to_string().into_bytes();
        let uhupkg = dir.path().join("update.uhupkg");
        write_uhupkg(
            &uhupkg,
            &[("metadata", &metadata), ("signature", &sign(&key, &metadata)), (SHA256SUM, OBJECT)],
        );

        let state = run(&mut context, uhupkg).await.unwrap();
        assert_state!(state, Validation);
        assert_eq!(fs::read(context.settings.update.download_dir.join(SHA256SUM)).unwrap(), OBJECT);
    }

    #[tokio::test]
    async fn invalid_signature_writes_no_object() {
        let setup = crate::tests::TestEnvironment::build().finish();
        let mut context = setup.gen_context();
        let dir = tempfile::tempdir().unwrap();
        install_pub_key(&mut context, dir.path());
        let other_key = PKey::from_rsa(Rsa::generate(2048).unwrap()).unwrap();

        let metadata = get_update_json(SHA256SUM).to_string().into_bytes();
        let uhupkg = dir.path().join("update.uhupkg");
        write_uhupkg(
            &uhupkg,
            &[
                ("metadata", &metadata),
                ("signature", &sign(&other_key, &metadata)),
                (SHA256SUM, OBJECT),
            ],
        );

        match run(&mut context, uhupkg).await {
            Err(TransitionError::Client(cloud::Error::InvalidSignature)) => {}
            res => panic!("Unexpected result from transition: {res:?}"),
        }
        assert!(!context.settings.update.download_dir.join(SHA256SUM).exists());
    }

    #[tokio::test]
    async fn sha256sum_outside_download_dir() {
        let setup = crate::tests::TestEnvironment::build().finish();
        let mut context = setup.gen_context();
        let dir = tempfile::tempdir().unwrap();

        // No public key on the device: the sha256sum check must stop the
        // write by itself.
        let download_dir = dir.path().join("download");
        context.settings.update.download_dir = download_dir;
        let sha256sum = "../escaped";
        let metadata = get_update_json(sha256sum).to_string().into_bytes();
        let uhupkg = dir.path().join("update.uhupkg");
        write_uhupkg(
            &uhupkg,
            &[("metadata", &metadata), ("signature", b"c2lnbg=="), (sha256sum, OBJECT)],
        );

        match run(&mut context, uhupkg).await {
            Err(TransitionError::UpdatePackage(update_package::Error::InvalidObjectSha256sum(
                _,
            ))) => {}
            res => panic!("Unexpected result from transition: {res:?}"),
        }
        assert!(!dir.path().join("escaped").exists());
    }
}
