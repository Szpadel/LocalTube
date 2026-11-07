use localtube::job_tracking::{
    manager::TaskManager,
    slots::TaskSlots,
    task::{TaskState, TaskType},
};
use std::sync::Arc;
use std::time::Duration;

// Helper to create a static task manager for tests
fn test_manager() -> TaskManager {
    TaskManager::new()
}

// Helper to create 2 test task slots
fn test_slots() -> Arc<TaskSlots> {
    Arc::new(TaskSlots::new(2))
}

#[tokio::test]
async fn test_queued_to_active_transition() {
    let manager = test_manager();
    let slots = test_slots();
    let queued = manager.add_task(TaskType::DownloadVideo, "Test Task".into());

    // Task should start in Queued state
    {
        let tasks = manager.tasks.lock().unwrap();
        let task_status = tasks.get(queued.id()).unwrap();
        assert!(
            matches!(task_status.state, TaskState::Queued),
            "Expected Queued state, got {:?}",
            task_status.state
        );
    }

    // Transition to active by taking a slot
    let active = queued.start(&slots).await;

    // Should now be InProgress
    let tasks = manager.tasks.lock().unwrap();
    let task_status = tasks.get(active.id()).unwrap();
    assert!(
        matches!(task_status.state, TaskState::InProgress),
        "Expected InProgress state, got {:?}",
        task_status.state
    );
}

#[tokio::test]
async fn test_tasks_queue_when_slots_full() {
    let manager = test_manager();
    let slots = test_slots();

    // Take both slots
    let first_slot = slots.acquire(&TaskType::DownloadVideo).await;
    let _second_slot = slots.acquire(&TaskType::DownloadVideo).await;

    // Create third task - should queue
    let queued = manager.add_task(TaskType::DownloadVideo, "Queued Task".into());
    let id = queued.id().to_string();

    // Try to start it in background (will block waiting for a slot)
    let slots_for_task = Arc::clone(&slots);
    let handle = tokio::spawn(async move { queued.start(&slots_for_task).await });

    // Give it time to wait for a slot
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Should still be Queued (waiting for a slot)
    {
        let tasks = manager.tasks.lock().unwrap();
        let task_status = tasks.get(&id).unwrap();
        assert!(
            matches!(task_status.state, TaskState::Queued),
            "Expected Queued state while waiting, got {:?}",
            task_status.state
        );
    }

    // Free one slot
    drop(first_slot);

    // Task should now transition to InProgress
    let _active = handle.await.unwrap();
    let tasks = manager.tasks.lock().unwrap();
    let task_status = tasks.get(&id).unwrap();
    assert!(
        matches!(task_status.state, TaskState::InProgress),
        "Expected InProgress after a slot is free, got {:?}",
        task_status.state
    );
}

#[tokio::test]
async fn test_active_task_complete() {
    let manager = test_manager();
    let slots = test_slots();
    let queued = manager.add_task(TaskType::DownloadVideo, "Complete Task".into());
    let id = queued.id().to_string();
    let active = queued.start(&slots).await;

    // Complete the task
    active.complete();

    // Should be in Completed state
    let tasks = manager.tasks.lock().unwrap();
    let task_status = tasks.get(&id).unwrap();
    assert!(
        matches!(task_status.state, TaskState::Completed),
        "Expected Completed state, got {:?}",
        task_status.state
    );
}

#[tokio::test]
async fn test_active_task_failed() {
    let manager = test_manager();
    let slots = test_slots();
    let queued = manager.add_task(TaskType::DownloadVideo, "Failed Task".into());
    let id = queued.id().to_string();
    let active = queued.start(&slots).await;

    // Mark as failed
    active.mark_failed("Test error message".to_string());

    // Should be in Failed state with error message
    let tasks = manager.tasks.lock().unwrap();
    let task_status = tasks.get(&id).unwrap();
    match &task_status.state {
        TaskState::Failed(msg) => {
            assert_eq!(msg, "Test error message", "Error message mismatch");
        }
        other => panic!("Expected Failed state, got {other:?}"),
    }
}

#[tokio::test]
async fn test_slot_released_on_drop() {
    let manager = test_manager();
    let slots = test_slots();

    // Take both slots via tasks
    let q1 = manager.add_task(TaskType::DownloadVideo, "Task 1".into());
    let q2 = manager.add_task(TaskType::DownloadVideo, "Task 2".into());
    let a1 = q1.start(&slots).await;
    let a2 = q2.start(&slots).await;

    // All slots should be taken
    assert_eq!(slots.available(), 0, "Expected 0 free slots");

    // Drop one active task
    drop(a1);

    // Give a tiny bit of time for the drop to complete
    tokio::time::sleep(Duration::from_millis(1)).await;

    // Should have one free slot now
    assert_eq!(slots.available(), 1, "Expected 1 free slot after drop");

    // Drop the second
    drop(a2);
    tokio::time::sleep(Duration::from_millis(1)).await;

    // Should have both slots free
    assert_eq!(
        slots.available(),
        2,
        "Expected 2 free slots after both dropped"
    );
}

#[tokio::test]
async fn test_concurrent_task_limits() {
    let manager = test_manager();
    let slots = test_slots();

    // Start exactly 2 tasks (our slot limit)
    let q1 = manager.add_task(TaskType::DownloadVideo, "Concurrent 1".into());
    let q2 = manager.add_task(TaskType::DownloadVideo, "Concurrent 2".into());

    let a1 = q1.start(&slots).await;
    let _a2 = q2.start(&slots).await;

    // Both should be InProgress
    {
        let tasks = manager.tasks.lock().unwrap();
        let in_progress_count = tasks
            .values()
            .filter(|t| matches!(t.state, TaskState::InProgress))
            .count();
        assert_eq!(in_progress_count, 2, "Expected 2 InProgress tasks");
    }

    // Try to start a third - should block
    let q3 = manager.add_task(TaskType::DownloadVideo, "Concurrent 3".into());
    let id3 = q3.id().to_string();

    let slots_for_task = Arc::clone(&slots);
    let handle = tokio::spawn(async move { q3.start(&slots_for_task).await });

    tokio::time::sleep(Duration::from_millis(50)).await;

    // Third should still be Queued
    {
        let tasks = manager.tasks.lock().unwrap();
        let task3_status = tasks.get(&id3).unwrap();
        assert!(
            matches!(task3_status.state, TaskState::Queued),
            "Third task should be Queued"
        );
        let in_progress_count = tasks
            .values()
            .filter(|t| matches!(t.state, TaskState::InProgress))
            .count();
        assert_eq!(in_progress_count, 2, "Should never exceed 2 InProgress");
    }

    // Complete one task to free a slot
    a1.complete();

    // Third task should now become active
    let _a3 = handle.await.unwrap();

    let tasks = manager.tasks.lock().unwrap();
    let task3_status = tasks.get(&id3).unwrap();
    assert!(
        matches!(task3_status.state, TaskState::InProgress),
        "Third task should now be InProgress"
    );
}

#[tokio::test]
async fn test_downloads_start_before_waiting_refreshes() {
    let manager = test_manager();
    let slots = Arc::new(TaskSlots::new(1));
    let running = manager
        .add_task(TaskType::DownloadVideo, "Running".into())
        .start(&slots)
        .await;
    let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
    let start_in_background = |task_type: TaskType, title: &'static str| {
        let queued = manager.add_task(task_type, title.into());
        let slots = Arc::clone(&slots);
        let started_tx = started_tx.clone();
        tokio::spawn(async move {
            let active = queued.start(&slots).await;
            started_tx.send((title, active)).unwrap();
        });
    };

    // Queue the tasks one by one, so that each waits before the next one.
    for title in ["Refresh 1", "Refresh 2", "Refresh 3"] {
        start_in_background(TaskType::RefreshIndex, title);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for title in ["Download 1", "Download 2"] {
        start_in_background(TaskType::DownloadVideo, title);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    drop(running);
    let mut start_order = Vec::new();
    for _ in 0..5 {
        let (title, active) = started_rx.recv().await.unwrap();
        start_order.push(title);
        drop(active);
    }

    assert_eq!(
        start_order,
        [
            "Download 1",
            "Download 2",
            "Refresh 1",
            "Refresh 2",
            "Refresh 3"
        ]
    );
}

#[tokio::test]
async fn test_refresh_starts_when_waiting_download_stops_waiting() {
    let manager = test_manager();
    let slots = Arc::new(TaskSlots::new(1));
    let running = manager
        .add_task(TaskType::RefreshIndex, "Running".into())
        .start(&slots)
        .await;
    let download = manager.add_task(TaskType::DownloadVideo, "Download".into());
    let refresh = manager.add_task(TaskType::RefreshIndex, "Refresh".into());
    let slots_for_download = Arc::clone(&slots);
    let waiting_download = tokio::spawn(async move { download.start(&slots_for_download).await });
    tokio::time::sleep(Duration::from_millis(10)).await;
    let slots_for_refresh = Arc::clone(&slots);
    let waiting_refresh = tokio::spawn(async move { refresh.start(&slots_for_refresh).await });
    tokio::time::sleep(Duration::from_millis(10)).await;

    // The download stops to wait while the slot is taken. Then the free
    // slot must go to the refresh.
    waiting_download.abort();
    assert!(waiting_download.await.unwrap_err().is_cancelled());
    drop(running);

    let _refresh = tokio::time::timeout(Duration::from_secs(1), waiting_refresh)
        .await
        .expect("the refresh must start")
        .unwrap();
}

#[tokio::test]
async fn test_metrics_report_queued_tasks() {
    let manager = test_manager();
    let slots = test_slots();
    let _running = manager
        .add_task(TaskType::DownloadVideo, "Running".into())
        .start(&slots)
        .await;
    let old = manager.add_task(TaskType::DownloadVideo, "Old".into());
    let _new = manager.add_task(TaskType::DownloadVideo, "New".into());
    manager
        .tasks
        .lock()
        .unwrap()
        .get_mut(old.id())
        .unwrap()
        .created_at -= Duration::from_secs(90);

    let metrics = manager.get_metrics();

    let downloads = &metrics.tasks[&TaskType::DownloadVideo].queue;
    assert_eq!(downloads.queued_count, 2);
    assert_eq!(downloads.running_count, 1);
    assert_eq!(downloads.oldest_queued_seconds, Some(90));
    let refreshes = &metrics.tasks[&TaskType::RefreshIndex].queue;
    assert_eq!(refreshes.queued_count, 0);
    assert_eq!(refreshes.oldest_queued_seconds, None);
}

#[tokio::test]
async fn test_cleanup_timing() {
    let manager = test_manager();
    let slots = test_slots();

    // Create and complete a task
    let queued = manager.add_task(TaskType::DownloadVideo, "Cleanup Test".into());
    let id = queued.id().to_string();
    let active = queued.start(&slots).await;
    active.complete();

    // Task should exist immediately after completion
    {
        let tasks = manager.tasks.lock().unwrap();
        assert!(
            tasks.contains_key(&id),
            "Task should exist after completion"
        );
    }

    // Should still exist after 3 seconds (cleanup is at 5s for completed)
    tokio::time::sleep(Duration::from_secs(3)).await;
    manager.cleanup_old_tasks();
    {
        let tasks = manager.tasks.lock().unwrap();
        assert!(tasks.contains_key(&id), "Task should still exist after 3s");
    }

    // Should be cleaned up after 6 seconds
    tokio::time::sleep(Duration::from_secs(3)).await;
    manager.cleanup_old_tasks();
    {
        let tasks = manager.tasks.lock().unwrap();
        assert!(
            !tasks.contains_key(&id),
            "Task should be cleaned up after 6s"
        );
    }
}

#[tokio::test]
async fn test_failed_task_cleanup_timing() {
    let manager = test_manager();
    let slots = test_slots();

    // Create and fail a task
    let queued = manager.add_task(TaskType::DownloadVideo, "Failed Cleanup Test".into());
    let id = queued.id().to_string();
    let active = queued.start(&slots).await;
    active.mark_failed("Test failure".to_string());

    // Should exist after 25 seconds (cleanup is at 30s for failed)
    tokio::time::sleep(Duration::from_secs(25)).await;
    manager.cleanup_old_tasks();
    {
        let tasks = manager.tasks.lock().unwrap();
        assert!(
            tasks.contains_key(&id),
            "Failed task should still exist after 25s"
        );
    }

    // Should be cleaned up after 35 seconds total
    tokio::time::sleep(Duration::from_secs(10)).await;
    manager.cleanup_old_tasks();
    {
        let tasks = manager.tasks.lock().unwrap();
        assert!(
            !tasks.contains_key(&id),
            "Failed task should be cleaned up after 35s"
        );
    }
}

#[tokio::test]
async fn test_cleanup_dropped_in_progress_task() {
    let manager = test_manager();
    let slots = test_slots();

    let queued = manager.add_task(TaskType::DownloadVideo, "Dropped InProgress".into());
    let id = queued.id().to_string();
    let active = queued.start(&slots).await;

    // Simulate cancellation before completion.
    drop(active);

    tokio::time::sleep(Duration::from_secs(6)).await;
    manager.cleanup_old_tasks();

    let tasks = manager.tasks.lock().unwrap();
    assert!(
        !tasks.contains_key(&id),
        "Dropped in-progress tasks should be reclaimed"
    );
}
