//! 用同步门闩精确覆盖初始化、注册、摘除和驱动实际析构之间的窗口。
use super::*;
use crate::manager::mock::{BlockAt, attach_blocked, attach_named, wait_until};
use tokio::time::timeout;

fn fresh(name: &str, _: &CancellationToken) -> Result<ActivePort, IoError> {
    let source = SerialManager::new();
    attach_named(&source, name, Behavior::Normal, 64);
    Ok(source.registry.lock().unwrap().active.remove(name).unwrap())
}

async fn open_must_fail(m: &SerialManager, code: ErrorCode) {
    let err = m
        .open_with("mock", Default::default(), |_, _| {
            panic!("同名端口仍被占用，不能进入驱动")
        })
        .await
        .unwrap_err();
    assert_eq!((err.code, err.stage), (code, ErrorStage::Open));
}

async fn independent_session(m: &SerialManager) {
    timeout(Duration::from_secs(3), async {
        let info = m.open_with("B", Default::default(), fresh).await.unwrap();
        assert_eq!(info.port.as_deref(), Some("B"));
        assert_eq!(
            m.request("B", Default::default())
                .unwrap()
                .write(b"B")
                .await
                .unwrap(),
            1
        );
        m.close("B").await.unwrap();
    })
    .await
    .expect("A 的初始化或回收不得阻塞 B");
}

#[tokio::test]
async fn slow_open_reserves_only_its_name_and_never_registers_after_cancellation() {
    for abort in [false, true] {
        let m = Arc::new(SerialManager::new());
        let token = CancellationToken::new();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let owner = m.clone();
        let cancel = token.clone();
        let task = tokio::spawn(async move {
            owner
                .open_with("mock", cancel, move |name, cancel| {
                    let active = fresh(name, cancel)?;
                    started.send(Arc::downgrade(&active.port)).unwrap();
                    wait.recv_timeout(Duration::from_secs(8)).unwrap();
                    Ok(active)
                })
                .await
        });
        let old = timeout(Duration::from_secs(3), ready)
            .await
            .unwrap()
            .unwrap();
        assert!(!m.available("mock").open);
        open_must_fail(&m, ErrorCode::PortAlreadyOpen).await;
        independent_session(&m).await;
        if abort {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            release.send(()).unwrap();
        } else {
            token.cancel();
            release.send(()).unwrap();
            let err = task.await.unwrap().unwrap_err();
            assert_eq!(
                (err.code, err.stage),
                (ErrorCode::Cancelled, ErrorStage::Open)
            );
        }
        wait_until(|| !m.registry.lock().unwrap().transitions.contains_key("mock")).await;
        assert!(old.upgrade().is_none());
        assert!(!m.available("mock").open);
        m.open_with("mock", Default::default(), fresh)
            .await
            .unwrap();
        m.close("mock").await.unwrap();
    }
}

#[tokio::test]
async fn driver_teardown_keeps_name_reserved_even_if_close_waiter_disappears() {
    for abort in [false, true] {
        let m = Arc::new(SerialManager::new());
        let a = attach_blocked(&m, BlockAt::Retire, Behavior::Normal);
        let stale = request(&m);
        let owner = m.clone();
        let token = CancellationToken::new();
        let cancel = token.clone();
        let task = tokio::spawn(async move { owner.close_cancellable("mock", cancel).await });
        timeout(Duration::from_secs(3), a.entered)
            .await
            .unwrap()
            .unwrap();
        assert!(!task.is_finished());
        assert!(!m.available("mock").open);
        assert_eq!(
            m.request("mock", Default::default()).err().unwrap().code,
            ErrorCode::PortClosing
        );
        assert_eq!(
            m.cancel_send("mock").unwrap_err().code,
            ErrorCode::PortClosing
        );
        assert_eq!(
            m.close("mock").await.unwrap_err().code,
            ErrorCode::PortClosing
        );
        token.cancel();
        if abort {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            open_must_fail(&m, ErrorCode::PortClosing).await;
            independent_session(&m).await;
            a.release.send(()).unwrap();
        } else {
            open_must_fail(&m, ErrorCode::PortClosing).await;
            independent_session(&m).await;
            assert!(!task.is_finished());
            a.release.send(()).unwrap();
            task.await.unwrap().unwrap();
        }
        wait_until(|| !m.registry.lock().unwrap().transitions.contains_key("mock")).await;
        m.open_with("mock", Default::default(), fresh)
            .await
            .unwrap();
        assert_eq!(
            stale.write(b"NO").await.unwrap_err().code,
            ErrorCode::PortClosing
        );
        assert_eq!(request(&m).write(b"NEW").await.unwrap(), 3);
        assert!(a.sent.lock().unwrap().is_empty());
        m.close("mock").await.unwrap();
    }
}

#[tokio::test]
async fn failed_open_and_pre_cancelled_open_leave_no_reservation() {
    let m = SerialManager::new();
    let token = CancellationToken::new();
    token.cancel();
    let cancelled = m
        .open_with("mock", token, |_, _| panic!("已取消的打开不应碰驱动"))
        .await
        .unwrap_err();
    assert_eq!(cancelled.code, ErrorCode::Cancelled);
    let failed = m
        .open_with("mock", Default::default(), |_, _| {
            Err(IoError::new(
                ErrorCode::OpenFailed,
                ErrorStage::Open,
                "mock open failed",
            ))
        })
        .await
        .unwrap_err();
    assert_eq!(failed.code, ErrorCode::OpenFailed);
    m.open_with("mock", Default::default(), fresh)
        .await
        .unwrap();
    open_must_fail(&m, ErrorCode::PortAlreadyOpen).await;
    m.close("mock").await.unwrap();
}

#[tokio::test]
async fn cancelling_close_before_removal_keeps_the_connection_but_not_old_work() {
    let m = SerialManager::new();
    let (sent, _) = attach(&m, Behavior::Normal);
    let held = hold_queue(&m, "mock").await;
    let stale = request(&m);
    let cancel = CancellationToken::new();
    let mut closing = Box::pin(m.close_cancellable("mock", cancel.clone()));
    poll_pending(closing.as_mut()).await;
    open_must_fail(&m, ErrorCode::PortClosing).await;
    cancel.cancel();
    drop(held);
    assert_eq!(closing.await.unwrap_err().code, ErrorCode::Cancelled);
    assert_eq!(
        stale.write(b"OLD").await.unwrap_err().code,
        ErrorCode::PortClosing
    );
    assert!(m.available("mock").open);
    request(&m).write(b"NEW").await.unwrap();
    assert_eq!(*sent.lock().unwrap(), b"NEW");
    m.close("mock").await.unwrap();
}
