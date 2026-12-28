//! Приём соединений. Свой цикл вместо `axum::serve`: тому нельзя задать срок на заголовки.

use crate::{util::log, wait_stop};
use axum::{extract::ConnectInfo, Extension, Router};
use hyper::server::conn::http1;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::{JoinHandle, JoinSet},
};

pub fn serve(
    listener: TcpListener,
    router: Router,
    headers: Duration,
    stopped: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut open = JoinSet::new();
        let stop = wait_stop(stopped.clone());
        tokio::pin!(stop);
        loop {
            tokio::select! {
                _ = &mut stop => break,
                Some(_) = open.join_next() => {}
                accepted = listener.accept() => match accepted {
                    Ok((tcp, peer)) => {
                        let router = router.clone();
                        open.spawn(connection(tcp, peer, router, headers, stopped.clone()));
                    }
                    Err(e) => {
                        // Обычно кончились дескрипторы: без паузы цикл занял бы ядро.
                        log!("соединение не принято: {e}");
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                },
            }
        }
        drop(listener);
        while open.join_next().await.is_some() {}
    })
}

async fn connection(
    tcp: TcpStream,
    peer: SocketAddr,
    router: Router,
    headers: Duration,
    stopped: watch::Receiver<bool>,
) {
    let _ = tcp.set_nodelay(true);
    let service = TowerToHyperService::new(router.layer(Extension(ConnectInfo(peer))));
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(headers)
        .serve_connection(TokioIo::new(tcp), service)
        .with_upgrades();
    tokio::pin!(connection);
    tokio::select! {
        _ = connection.as_mut() => return,
        _ = wait_stop(stopped) => connection.as_mut().graceful_shutdown(),
    }
    let _ = connection.await;
}
