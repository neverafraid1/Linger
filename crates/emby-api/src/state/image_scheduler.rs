use super::*;

/// A small, bounded set of image decode lanes with newest-first dispatch per
/// user and round-robin fairness between users. This keeps a fast scroll
/// responsive without permitting one client to starve everyone else's artwork
/// requests or allowing an unbounded number of full-size decodes in memory.
pub(super) struct ImageRenderScheduler {
    pub(super) queue: StdMutex<ImageRenderQueue>,
}

pub(super) struct ImageRenderQueue {
    pub(super) active: usize,
    max_concurrent: usize,
    pub(super) pending: HashMap<Uuid, VecDeque<oneshot::Sender<ImageRenderPermit>>>,
    users: VecDeque<Uuid>,
}

impl ImageRenderQueue {
    pub(super) fn new(max_concurrent: usize) -> Self {
        Self {
            active: 0,
            max_concurrent: max_concurrent.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY),
            pending: HashMap::new(),
            users: VecDeque::new(),
        }
    }
}

pub(crate) struct ImageRenderPermit {
    scheduler: Arc<ImageRenderScheduler>,
    armed: bool,
}

impl Drop for ImageRenderPermit {
    fn drop(&mut self) {
        if self.armed {
            self.scheduler.release();
        }
    }
}

impl ImageRenderScheduler {
    pub(super) fn new(max_concurrent: usize) -> Self {
        Self {
            queue: StdMutex::new(ImageRenderQueue::new(max_concurrent)),
        }
    }

    pub(super) fn set_max_concurrent(self: &Arc<Self>, limit: usize) {
        let clamped = limit.clamp(1, MAX_IMAGE_RENDER_CONCURRENCY);
        let mut to_grant = Vec::new();
        {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.max_concurrent = clamped;
            while queue.active < queue.max_concurrent {
                let Some(sender) = Self::pop_next_waiter(&mut queue) else {
                    break;
                };
                queue.active += 1;
                to_grant.push(sender);
            }
        }
        for sender in to_grant {
            let permit = ImageRenderPermit {
                scheduler: Arc::clone(self),
                armed: true,
            };
            if let Err(mut returned_permit) = sender.send(permit) {
                returned_permit.armed = false;
                self.release();
            }
        }
    }

    fn pop_next_waiter(queue: &mut ImageRenderQueue) -> Option<oneshot::Sender<ImageRenderPermit>> {
        while let Some(user_id) = queue.users.pop_front() {
            let Some(pending) = queue.pending.get_mut(&user_id) else {
                continue;
            };
            // Latest request wins for this user; users themselves take turns
            // through the outer deque.
            let sender = pending.pop_back();
            if pending.is_empty() {
                queue.pending.remove(&user_id);
            } else {
                queue.users.push_back(user_id);
            }
            if let Some(sender) = sender
                && !sender.is_closed()
            {
                return Some(sender);
            }
        }
        None
    }

    pub(super) async fn acquire(self: &Arc<Self>, user_id: Uuid) -> AppResult<ImageRenderPermit> {
        let receiver = {
            let mut queue = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.active < queue.max_concurrent {
                queue.active += 1;
                None
            } else {
                let pending = queue.pending.entry(user_id).or_default();
                if pending.len() >= 16 {
                    pending.retain(|sender| !sender.is_closed());
                }
                let (sender, receiver) = oneshot::channel();
                let was_empty = pending.is_empty();
                pending.push_back(sender);
                if was_empty && !queue.users.contains(&user_id) {
                    queue.users.push_back(user_id);
                }
                Some(receiver)
            }
        };
        if let Some(receiver) = receiver {
            // Ownership of the active slot is transferred inside the oneshot
            // channel as an armed `ImageRenderPermit`. If this future is
            // cancelled after `send` and before `acquire` polls again, dropping
            // `receiver` automatically drops the queued permit and calls
            // `release()`, preventing permanent lane leaks.
            return receiver.await.map_err(|_| {
                AppError::InternalError("Image render scheduler stopped unexpectedly".into())
            });
        }
        Ok(ImageRenderPermit {
            scheduler: Arc::clone(self),
            armed: true,
        })
    }

    fn release(self: &Arc<Self>) {
        loop {
            let next = {
                let mut queue = self
                    .queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // If `max_concurrent` was shrunk live below `active`, release
                // this lane without handing it to a waiter until active count
                // drops back under the new limit.
                if queue.active > queue.max_concurrent {
                    queue.active = queue.active.saturating_sub(1);
                    return;
                }
                match Self::pop_next_waiter(&mut queue) {
                    Some(sender) => sender,
                    None => {
                        queue.active = queue.active.saturating_sub(1);
                        return;
                    }
                }
            };

            let permit = ImageRenderPermit {
                scheduler: Arc::clone(self),
                armed: true,
            };
            match next.send(permit) {
                Ok(()) => return,
                Err(mut returned_permit) => {
                    // The waiter disconnected in the narrow window after
                    // `is_closed()`. Disarm before dropping so `Arc` refcount
                    // is released cleanly without recursive `release()`, then
                    // continue trying the next queued waiter.
                    returned_permit.armed = false;
                }
            }
        }
    }
}
