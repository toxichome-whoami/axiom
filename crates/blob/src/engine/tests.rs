/*
 * Blob engine integration tests.
 * Owned by: crates/blob
 */

use super::*;
    #[tokio::test]
    async fn test_blob_engine_inline_and_large_flow() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, true)
            .await
            .unwrap();

        let ns = "test-ns";

        // 1. Small inline object (<= 64 bytes)
        let small_data = b"small inline payload";
        let meta1 = engine
            .put(ns, "small.txt", Some("text/plain"), small_data)
            .await
            .unwrap();
        assert!(meta1.inline);
        assert_eq!(meta1.size, small_data.len() as u64);

        let (read_meta1, read_bytes1) = engine.get_bytes(ns, "small.txt").await.unwrap();
        assert_eq!(read_meta1.hash, meta1.hash);
        assert_eq!(&read_bytes1[..], small_data);

        // 2. Large object (> 64 bytes)
        let large_data = vec![42u8; 256];
        let meta2 = engine
            .put(
                ns,
                "large.bin",
                Some("application/octet-stream"),
                &large_data,
            )
            .await
            .unwrap();
        assert!(!meta2.inline);
        assert_eq!(meta2.size, 256);

        let (read_meta2, read_bytes2) = engine.get_bytes(ns, "large.bin").await.unwrap();
        assert_eq!(read_meta2.hash, meta2.hash);
        assert_eq!(read_bytes2, large_data);

        // 3. Deduplication check: storing identical large data under a second key
        let meta3 = engine
            .put(ns, "copy_large.bin", None, &large_data)
            .await
            .unwrap();
        assert_eq!(meta3.hash, meta2.hash);

        let stats = engine.stats().unwrap();
        assert_eq!(stats.total_objects, 3);
        assert_eq!(stats.unique_blobs, 2);
        assert_eq!(stats.dedup_saved_bytes, 256); // 1 duplicate large object saved 256 bytes

        // 4. Verify integrity
        assert!(engine.verify_integrity(ns, "large.bin").await.unwrap());

        // 5. List items
        let list = engine.list(ns, None, None, 10).unwrap();
        assert_eq!(list.items.len(), 3);

        // 6. Delete first large copy (underlying file should still exist for second key)
        assert!(engine.delete(ns, "large.bin").await.unwrap());
        let (_, still_there) = engine.get_bytes(ns, "copy_large.bin").await.unwrap();
        assert_eq!(still_there, large_data);

        // 7. Delete second large copy (now physical file is deleted)
        assert!(engine.delete(ns, "copy_large.bin").await.unwrap());
        assert!(engine.get(ns, "copy_large.bin").await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_filesystem_operations() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, true)
            .await
            .unwrap();

        let ns = "fs-test";

        // 1. Put initial files in virtual directory
        engine
            .put(ns, "docs/readme.txt", Some("text/plain"), b"hello world")
            .await
            .unwrap();
        engine
            .put(ns, "docs/spec.pdf", Some("application/pdf"), b"pdf content")
            .await
            .unwrap();

        // 2. Copy blob
        let copied = engine
            .copy_blob(ns, "docs/readme.txt", ns, "docs/readme_copy.txt")
            .await
            .unwrap();
        assert_eq!(copied.size, 11);
        let (_, copy_bytes) = engine.get_bytes(ns, "docs/readme_copy.txt").await.unwrap();
        assert_eq!(&copy_bytes[..], b"hello world");

        // 3. Move blob (rename)
        let moved = engine
            .move_blob(ns, "docs/readme_copy.txt", ns, "docs/readme_renamed.txt")
            .await
            .unwrap();
        assert_eq!(moved.size, 11);
        assert!(engine.get(ns, "docs/readme_copy.txt").await.is_err());
        assert!(engine.get(ns, "docs/readme_renamed.txt").await.is_ok());

        // 4. Copy prefix (folder copy)
        let copied_count = engine
            .copy_prefix(ns, "docs/", ns, "backup/docs/")
            .await
            .unwrap();
        assert_eq!(copied_count, 3);
        assert!(engine.get(ns, "backup/docs/readme.txt").await.is_ok());
        assert!(engine.get(ns, "backup/docs/spec.pdf").await.is_ok());
        assert!(engine
            .get(ns, "backup/docs/readme_renamed.txt")
            .await
            .is_ok());

        // 5. Delete prefix (folder delete)
        let deleted_count = engine.delete_prefix(ns, "backup/").await.unwrap();
        assert_eq!(deleted_count, 3);
        assert!(engine.get(ns, "backup/docs/readme.txt").await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_range_requests() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 16, 1024 * 1024, false)
            .await
            .unwrap();

        let ns = "range-test";

        // 1. Inline payload (10 bytes <= 16)
        let inline_data = b"0123456789";
        engine
            .put(ns, "inline.txt", None, inline_data)
            .await
            .unwrap();

        let (_, r1, data1) = engine
            .get_range(ns, "inline.txt", 2, Some(6))
            .await
            .unwrap();
        assert_eq!(r1.start, 2);
        assert_eq!(r1.end, 6);
        assert_eq!(r1.length(), 5);
        if let BlobData::Inline(b) = data1 {
            assert_eq!(&b[..], b"23456");
        } else {
            panic!("Expected inline blob");
        }

        // 2. Large disk payload (100 bytes > 16)
        let large_data: Vec<u8> = (0..100).collect();
        engine
            .put(ns, "large.bin", None, &large_data)
            .await
            .unwrap();

        let (_, r2, data2) = engine
            .get_range(ns, "large.bin", 10, Some(19))
            .await
            .unwrap();
        assert_eq!(r2.start, 10);
        assert_eq!(r2.end, 19);
        assert_eq!(r2.length(), 10);
        if let BlobData::File(mut file, len) = data2 {
            assert_eq!(len, 10);
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; 10];
            file.read_exact(&mut buf).await.unwrap();
            assert_eq!(buf, (10..20).collect::<Vec<u8>>());
        } else {
            panic!("Expected file blob");
        }

        // 3. Out-of-bounds range checks
        assert!(engine.get_range(ns, "large.bin", 100, None).await.is_err());
        assert!(engine
            .get_range(ns, "large.bin", 50, Some(40))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_chunked_upload_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, false)
            .await
            .unwrap();

        let ns = "chunk-test";
        let session = engine
            .init_chunked_upload(ns, "assembled.bin", Some("application/octet-stream"), None)
            .await
            .unwrap();

        let part1 = b"AAAA";
        let part2 = b"BBBB";
        let part3 = b"CCCC";

        // Write parts (even in out-of-order sequence)
        engine
            .write_chunk(&session.upload_id, 2, part2)
            .await
            .unwrap();
        engine
            .write_chunk(&session.upload_id, 1, part1)
            .await
            .unwrap();
        engine
            .write_chunk(&session.upload_id, 3, part3)
            .await
            .unwrap();

        // Complete upload
        let meta = engine
            .complete_chunked_upload(&session.upload_id)
            .await
            .unwrap();
        assert_eq!(meta.size, 12);

        // Verify assembled content
        let (_, content) = engine.get_bytes(ns, "assembled.bin").await.unwrap();
        assert_eq!(&content[..], b"AAAABBBBCCCC");

        // Verify session deleted after completion
        assert!(engine
            .complete_chunked_upload(&session.upload_id)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_scrubbing_and_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 1024 * 1024, false)
            .await
            .unwrap();

        let ns = "scrub-test";
        let payload = vec![77u8; 128]; // Disk file
        let meta = engine
            .put_with_options(ns, "temp.bin", None, &payload, Some(0), None)
            .await
            .unwrap();

        // Scrub check passes
        assert!(engine.scrub_blob(&meta.hash).await.unwrap());
        let (verified, corrupted) = engine.scrub_all().await.unwrap();
        assert_eq!(verified, 1);
        assert_eq!(corrupted, 0);

        // Sweep expired blobs (TTL = 0s)
        let swept_count = engine.sweep_expired().await.unwrap();
        assert_eq!(swept_count, 1);
        assert!(engine.get(ns, "temp.bin").await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_prefix_self_nesting_prevention() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 1024 * 1024, false)
            .await
            .unwrap();

        let ns = "nest-test";
        engine
            .put(ns, "folder/file.txt", None, b"hello")
            .await
            .unwrap();

        // 1. Same prefix should fail
        let copy_same = engine.copy_prefix(ns, "folder/", ns, "folder/").await;
        assert!(copy_same.is_err());

        let move_same = engine.move_prefix(ns, "folder/", ns, "folder/").await;
        assert!(move_same.is_err());

        // 2. Sub-prefix should fail (prevents infinite loop)
        let copy_sub = engine.copy_prefix(ns, "folder/", ns, "folder/sub/").await;
        assert!(copy_sub.is_err());

        let move_sub = engine.move_prefix(ns, "folder/", ns, "folder/sub/").await;
        assert!(move_sub.is_err());

        // 3. Different destination prefix should succeed
        let move_valid = engine.move_prefix(ns, "folder/", ns, "other/").await;
        assert!(move_valid.is_ok());
        assert_eq!(move_valid.unwrap(), 1);
        assert!(engine.get(ns, "other/file.txt").await.is_ok());
        assert!(engine.get(ns, "folder/file.txt").await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_resumable_upload_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 1024 * 1024, true)
            .await
            .unwrap();

        let ns = "resumable-ns";
        let full_data = b"0123456789ABCDEF0123456789ABCDEF"; // 32 bytes
        let total_size = full_data.len() as u64;

        let session = engine
            .init_resumable_upload(
                ns,
                "resumable.bin",
                Some("application/octet-stream"),
                Some(total_size),
                None,
                Some("test_user"),
                None,
            )
            .await
            .unwrap();

        // 1. Initial offset is 0
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            0
        );

        // 2. Upload first chunk (16 bytes)
        let chunk1 = &full_data[0..16];
        let written1 = engine
            .write_resumable_bytes(&session.upload_id, 0, chunk1)
            .await
            .unwrap();
        assert_eq!(written1, 16);
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            16
        );

        // 3. Upload second chunk (16 bytes) at offset 16
        let chunk2 = &full_data[16..32];
        let written2 = engine
            .write_resumable_bytes(&session.upload_id, 16, chunk2)
            .await
            .unwrap();
        assert_eq!(written2, 16);
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            32
        );

        // 4. Finalize
        let meta = engine
            .finalize_resumable_upload(&session.upload_id)
            .await
            .unwrap();
        assert_eq!(meta.size, 32);

        // 5. Verify payload matches original 32 bytes
        let (_, retrieved) = engine.get_bytes(ns, "resumable.bin").await.unwrap();
        assert_eq!(&retrieved[..], full_data);
    }

    #[tokio::test]
    async fn test_blob_engine_resumable_interruption_and_gap_protection() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 1024 * 1024, true)
            .await
            .unwrap();

        let ns = "gap-ns";
        let session = engine
            .init_resumable_upload(ns, "gap.bin", None, Some(100), None, None, None)
            .await
            .unwrap();

        // Write first 40 bytes
        let chunk1 = vec![b'A'; 40];
        engine
            .write_resumable_bytes(&session.upload_id, 0, &chunk1)
            .await
            .unwrap();
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            40
        );

        // Gap write: client attempts to write at offset 60 (skipping bytes 40-59)
        let chunk_gap = vec![b'B'; 20];
        let gap_err = engine
            .write_resumable_bytes(&session.upload_id, 60, &chunk_gap)
            .await;
        assert!(gap_err.is_err());
        match gap_err.unwrap_err() {
            BlobError::OffsetMismatch { expected, actual } => {
                assert_eq!(expected, 40);
                assert_eq!(actual, 60);
            }
            other => panic!("Expected OffsetMismatch, got {:?}", other),
        }

        // Server confirmed offset still 40 (gap write rejected)
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            40
        );

        // Rewind write: client retries from offset 30 (rewind 10 bytes)
        let chunk_rewind = vec![b'C'; 30];
        engine
            .write_resumable_bytes(&session.upload_id, 30, &chunk_rewind)
            .await
            .unwrap();
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            60
        );

        // Complete remaining 40 bytes (60..100)
        let chunk_end = vec![b'D'; 40];
        engine
            .write_resumable_bytes(&session.upload_id, 60, &chunk_end)
            .await
            .unwrap();
        assert_eq!(
            engine.get_upload_offset(&session.upload_id).await.unwrap(),
            100
        );

        let meta = engine
            .finalize_resumable_upload(&session.upload_id)
            .await
            .unwrap();
        assert_eq!(meta.size, 100);
    }

    #[tokio::test]
    async fn test_blob_engine_resumable_server_restart_recovery() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().to_path_buf();

        let upload_id;
        let test_data = b"RESTART_RESUME_TEST_DATA_PERSISTENCE";
        let part1 = &test_data[0..16]; // 16 bytes
        let part2 = &test_data[16..]; // remaining 20 bytes

        // Phase 1: Upload first part in initial server instance
        {
            let engine1 = BlobEngine::new(&path, 8, 1024 * 1024, true).await.unwrap();
            let session = engine1
                .init_resumable_upload(
                    "restart-ns",
                    "restart.txt",
                    None,
                    Some(test_data.len() as u64),
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
            upload_id = session.upload_id.clone();

            let written = engine1
                .write_resumable_bytes(&upload_id, 0, part1)
                .await
                .unwrap();
            assert_eq!(written, 16);
            assert_eq!(engine1.get_upload_offset(&upload_id).await.unwrap(), 16);
            // Engine1 is dropped here (simulating server crash or reboot)
        }

        // Phase 2: Open brand-new BlobEngine instance on the exact same directory
        {
            let engine2 = BlobEngine::new(&path, 8, 1024 * 1024, true).await.unwrap();

            // Session exists in persistent index
            let session = engine2
                .get_upload_session(&upload_id)
                .unwrap()
                .expect("Session must survive restart");
            assert_eq!(session.key, "restart.txt");

            // Server-confirmed offset survived restart on disk
            let offset = engine2.get_upload_offset(&upload_id).await.unwrap();
            assert_eq!(
                offset, 16,
                "Confirmed offset must match persisted file size after restart"
            );

            // Resume upload of remaining bytes from offset 16
            let written = engine2
                .write_resumable_bytes(&upload_id, offset, part2)
                .await
                .unwrap();
            assert_eq!(written, part2.len() as u64);
            assert_eq!(
                engine2.get_upload_offset(&upload_id).await.unwrap(),
                test_data.len() as u64
            );

            // Finalize upload
            let meta = engine2.finalize_resumable_upload(&upload_id).await.unwrap();
            assert_eq!(meta.size, test_data.len() as u64);

            let (_, content) = engine2
                .get_bytes("restart-ns", "restart.txt")
                .await
                .unwrap();
            assert_eq!(&content[..], test_data);
        }
    }

    #[tokio::test]
    async fn test_blob_engine_resumable_simulation_14gb_of_20gb() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 50 * 1024 * 1024 * 1024, false)
            .await
            .unwrap();

        const GIB: u64 = 1024 * 1024 * 1024;
        let total_size: u64 = 20 * GIB; // 20 GB
        let uploaded_part1: u64 = 14 * GIB; // 14 GB
        let _remaining_part2: u64 = 6 * GIB; // 6 GB

        // 1. Initialize session for a 20 GB file
        let session = engine
            .init_resumable_upload(
                "video-bucket",
                "large_20gb_video.mp4",
                Some("video/mp4"),
                Some(total_size),
                None,
                Some("video_uploader"),
                None,
            )
            .await
            .unwrap();

        // 2. Simulate 14 GB upload using sparse file allocation (zero physical disk consumption)
        engine
            .set_staging_len_for_test(&session.upload_id, uploaded_part1)
            .await
            .unwrap();

        // 3. Network drops! Client reconnects and queries server-confirmed offset
        let confirmed_offset = engine.get_upload_offset(&session.upload_id).await.unwrap();
        assert_eq!(
            confirmed_offset, uploaded_part1,
            "Server confirmed offset must be exactly 14 GB (15,032,385,536 bytes)"
        );

        // 4. Verify client cannot skip ahead: client asking for 15 GB must be rejected
        let invalid_chunk = vec![0u8; 1024];
        let bad_skip = engine
            .write_resumable_bytes(&session.upload_id, 15 * GIB, &invalid_chunk)
            .await;
        assert!(bad_skip.is_err());

        // 5. Client resumes uploading from the confirmed 14 GB offset up to 20 GB
        engine
            .set_staging_len_for_test(&session.upload_id, total_size)
            .await
            .unwrap();
        let final_offset = engine.get_upload_offset(&session.upload_id).await.unwrap();
        assert_eq!(final_offset, total_size, "Final offset must equal 20 GB");

        // 6. Complete and verify finalization handles the full 20 GB file
        let meta = engine
            .finalize_resumable_upload(&session.upload_id)
            .await
            .unwrap();
        assert_eq!(meta.size, total_size);
        assert_eq!(meta.content_type, "video/mp4");
        assert!(!meta.inline);

        // Verify head metadata reflects the full 20 GB object
        let head_meta = engine.head("video-bucket", "large_20gb_video.mp4").unwrap();
        assert_eq!(head_meta.size, 20 * GIB);
    }

    #[tokio::test]
    async fn test_blob_engine_resumable_checksum_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 1024 * 1024, true)
            .await
            .unwrap();

        let expected_wrong_hash =
            "0000000000000000000000000000000000000000000000000000000000000000";
        let session = engine
            .init_resumable_upload(
                "cs-ns",
                "corrupt.bin",
                None,
                Some(5),
                Some(expected_wrong_hash),
                None,
                None,
            )
            .await
            .unwrap();

        engine
            .write_resumable_bytes(&session.upload_id, 0, b"HELLO")
            .await
            .unwrap();

        // Finalization must fail with ChecksumMismatch and not commit blob to metadata index
        let result = engine.finalize_resumable_upload(&session.upload_id).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            BlobError::ChecksumMismatch { expected, .. } => {
                assert_eq!(expected, expected_wrong_hash);
            }
            other => panic!("Expected ChecksumMismatch, got {:?}", other),
        }

        // Object must NOT exist in the index
        assert!(engine.get("cs-ns", "corrupt.bin").await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_resumable_ttl_expiry_sweep() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 8, 1024 * 1024, false)
            .await
            .unwrap();

        // Create upload session
        let mut session = engine
            .init_resumable_upload(
                "ttl-ns",
                "expired.bin",
                None,
                Some(10),
                None,
                None,
                Some(3600),
            )
            .await
            .unwrap();

        engine
            .write_resumable_bytes(&session.upload_id, 0, b"12345")
            .await
            .unwrap();

        // Expire the session explicitly in metadata
        session.expires_at = 1;
        engine.index.save_upload_session(&session).unwrap();

        // Sweep expired upload sessions
        let swept = engine.sweep_expired_upload_sessions().await.unwrap();
        assert!(swept >= 1);

        // Session must be purged
        assert!(engine
            .get_upload_session(&session.upload_id)
            .unwrap()
            .is_none());
        assert!(engine.get_upload_offset(&session.upload_id).await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_public_namespace_and_batch_delete() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, false)
            .await
            .unwrap();

        let ns = "public-media";
        let info = engine.create_namespace(ns, None, true).unwrap();
        assert!(info.is_public);
        assert!(engine.is_namespace_public(ns).unwrap());

        // Put object with custom metadata tags
        let mut custom_meta = std::collections::HashMap::new();
        custom_meta.insert("author".to_string(), "alice".to_string());
        custom_meta.insert("license".to_string(), "mit".to_string());

        let meta = engine
            .put_with_options(
                ns,
                "banner.jpg",
                Some("image/jpeg"),
                b"JPEG_BINARY_DATA",
                None,
                Some(custom_meta.clone()),
            )
            .await
            .unwrap();

        assert_eq!(meta.metadata.get("author").unwrap(), "alice");
        assert_eq!(meta.metadata.get("license").unwrap(), "mit");

        // Put another object
        engine
            .put(ns, "logo.png", Some("image/png"), b"PNG_DATA")
            .await
            .unwrap();

        // Batch delete both objects
        let del_res = engine
            .delete_objects(
                ns,
                &[
                    "banner.jpg".to_string(),
                    "logo.png".to_string(),
                    "nonexistent.txt".to_string(),
                ],
            )
            .await
            .unwrap();

        assert_eq!(del_res.deleted.len(), 3);
        assert!(del_res.errors.is_empty());
        assert!(engine.get(ns, "banner.jpg").await.is_err());
        assert!(engine.get(ns, "logo.png").await.is_err());
    }

    #[tokio::test]
    async fn test_blob_engine_delete_subfolder_preserves_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, false)
            .await
            .unwrap();

        let ns = "folders-test";
        engine.create_namespace(ns, None, false).unwrap();

        // Create a subfolder with a file inside a parent folder
        engine
            .put(
                ns,
                "main/sub/test.txt",
                Some("text/plain"),
                b"subfolder file",
            )
            .await
            .unwrap();

        // Verify file exists under main/ and main/sub/
        let main_items = engine.list(ns, Some("main/"), None, 10).unwrap().items;
        assert_eq!(main_items.len(), 1);

        // Delete the subfolder prefix
        let deleted = engine.delete_prefix(ns, "main/sub/").await.unwrap();
        assert_eq!(deleted, 1);

        // Verify subfolder file is gone
        assert!(engine.get(ns, "main/sub/test.txt").await.is_err());

        // Verify parent directory marker was preserved / recreated so the parent folder still exists
        let remaining_main = engine.list(ns, Some("main/"), None, 10).unwrap().items;
        assert!(!remaining_main.is_empty());
        assert_eq!(remaining_main[0].key, "main/.axiom_dir");

        // Deleting the parent directory directly removes everything
        let deleted_parent = engine.delete_prefix(ns, "main/").await.unwrap();
        assert_eq!(deleted_parent, 1);

        let empty_items = engine.list(ns, Some("main/"), None, 10).unwrap().items;
        assert!(empty_items.is_empty());
    }

    #[tokio::test]
    async fn test_concurrent_put_delete_same_hash_no_data_loss() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = std::sync::Arc::new(
            BlobEngine::new(tmp.path(), 16, 1024 * 1024, true)
                .await
                .unwrap(),
        );
        let payload = vec![0xABu8; 1024];

        let mut handles = Vec::new();
        for i in 0..8 {
            let eng = engine.clone();
            let data = payload.clone();
            handles.push(tokio::spawn(async move {
                let key = format!("k-{}", i % 2);
                for _ in 0..5 {
                    let _ = eng.put("race-ns", &key, None, &data).await.unwrap();
                    let _ = eng.delete("race-ns", "k-other").await;
                }
            }));
        }
        for h in handles {
            h.await.unwrap();
        }

        // Survivor keys must still read intact
        let meta = engine.put("race-ns", "k-0", None, &payload).await.unwrap();
        let (_m, bytes) = engine.get_bytes("race-ns", "k-0").await.unwrap();
        assert_eq!(bytes, payload);
        assert!(engine.store.exists(&meta.hash).await);
    }

    #[tokio::test]
    async fn test_put_condition_and_reconcile() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 16, 1024 * 1024, true)
            .await
            .unwrap();

        let meta = engine
            .put_with_condition(
                "cond-ns",
                "obj.bin",
                None,
                b"payload-larger-than-16-bytes-1",
                None,
                None,
                &crate::models::PutCondition::IfNoneMatchAny,
            )
            .await
            .unwrap();

        // Duplicate IfNoneMatchAny must fail with PreconditionFailed
        let err = engine
            .put_with_condition(
                "cond-ns",
                "obj.bin",
                None,
                b"payload-larger-than-16-bytes-2",
                None,
                None,
                &crate::models::PutCondition::IfNoneMatchAny,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, BlobError::PreconditionFailed(_)));

        // IfMatch with correct hash succeeds
        let meta2 = engine
            .put_with_condition(
                "cond-ns",
                "obj.bin",
                None,
                b"payload-larger-than-16-bytes-2",
                None,
                None,
                &crate::models::PutCondition::IfMatch(meta.hash),
            )
            .await
            .unwrap();
        assert_ne!(meta2.size, 0);

        let (repaired_refs, repaired_ns, _unlinked) = engine.reconcile().await.unwrap();
        assert_eq!(repaired_refs, 0);
        assert_eq!(repaired_ns, 0);
    }

    #[tokio::test]
    async fn test_scrub_batch_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 16, 1024 * 1024, true)
            .await
            .unwrap();
        for i in 0..3 {
            let data = format!("large-blob-content-for-scrub-{}", i).into_bytes();
            engine
                .put("scrub-ns", &format!("f{}", i), None, &data)
                .await
                .unwrap();
        }
        let (v1, c1, done1) = engine.scrub_batch(2).await.unwrap();
        assert_eq!((v1, c1, done1), (2, 0, false));
        let (v2, c2, done2) = engine.scrub_batch(2).await.unwrap();
        assert_eq!((v2, c2, done2), (1, 0, true));
    }

    #[tokio::test]
    async fn test_object_versioning_flow() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, true)
            .await
            .unwrap();
        let ns = "ver-ns";
        engine.create_namespace(ns, None, false).unwrap();
        engine
            .update_namespace(ns, None, None, None, None, Some(true))
            .unwrap();

        let v1 = engine.put(ns, "doc.txt", None, b"first").await.unwrap();
        let v2 = engine.put(ns, "doc.txt", None, b"second").await.unwrap();
        assert_ne!(v1.version_id, v2.version_id);

        let (_, cur) = engine.get_bytes(ns, "doc.txt").await.unwrap();
        assert_eq!(&cur[..], b"second");

        let versions = engine.list_versions(ns, "doc.txt").unwrap();
        assert_eq!(versions.len(), 2);
        assert!(versions[0].is_current);
        assert_eq!(versions[0].version_id, v2.version_id.clone().unwrap());

        let old_meta = engine
            .head_version(ns, "doc.txt", v1.version_id.as_deref().unwrap())
            .unwrap();
        assert_eq!(old_meta.hash, v1.hash);

        // Delete current creates a delete marker and keeps old versions
        assert!(engine.delete(ns, "doc.txt").await.unwrap());
        assert!(engine.get(ns, "doc.txt").await.is_err());
        let versions = engine.list_versions(ns, "doc.txt").unwrap();
        assert!(versions.iter().any(|v| v.metadata.is_delete_marker));
        assert!(versions
            .iter()
            .any(|v| v.version_id == v1.version_id.clone().unwrap()));

        // Deleting the old version permanently removes it
        assert!(engine
            .delete_version(ns, "doc.txt", v1.version_id.as_deref().unwrap())
            .await
            .unwrap());
        assert!(engine
            .head_version(ns, "doc.txt", v1.version_id.as_deref().unwrap())
            .is_err());

        // Reconcile must not steal content refs of archived versions
        let (repaired_refs, _repaired_ns, _unlinked) = engine.reconcile().await.unwrap();
        assert_eq!(repaired_refs, 0);
    }

    #[tokio::test]
    async fn test_object_tags() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = BlobEngine::new(tmp.path(), 64, 1024 * 1024, true)
            .await
            .unwrap();
        engine.put("tag-ns", "a.txt", None, b"data").await.unwrap();
        let mut tags = std::collections::HashMap::new();
        tags.insert("env".to_string(), "prod".to_string());
        let meta = engine.set_tags("tag-ns", "a.txt", tags.clone()).unwrap();
        assert_eq!(meta.tags.get("env").map(String::as_str), Some("prod"));
        assert_eq!(engine.get_tags("tag-ns", "a.txt").unwrap(), tags);
        let cleared = engine
            .set_tags("tag-ns", "a.txt", std::collections::HashMap::new())
            .unwrap();
        assert!(cleared.tags.is_empty());
    }
