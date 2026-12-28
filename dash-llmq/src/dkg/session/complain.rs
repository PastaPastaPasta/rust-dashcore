//! The complaint phase (LQ4 §2.6): our complaint, from the members that sent nothing, the bad
//! connections and the shares we could not verify; and each received complaint.

use std::sync::Arc;

use dash_evo::llmq::OperatorKeyView;
use dash_evo::types::ProTxHash;

use super::batch::DkgInv;
use super::preverify::MsgPhase;
use super::{DkgEnv, DkgFault, DkgSession, Me, SessionStatusBit, Stage};
use crate::dkg::conn::ConnSnapshot;
use crate::dkg::history::{HistoryVotes, SigningHistory, signing_history_expiring_until};
use crate::dkg::wire::Complaint;

impl<E: OperatorKeyView> DkgSession<E> {
    /// `VerifyAndComplain` (`a/dkgsession.cpp:185-224`) over DK1's connection snapshot `conn`:
    /// the pending verify, then each member that is not bad and sent no contribution is marked
    /// bad, then `VerifyConnectionAndMinProtoVersions`, then `SendComplaint`. `None` for a
    /// non-member or when there is nothing to complain about.
    ///
    /// # Errors
    ///
    /// [`DkgFault::PhaseOrder`] unless the session has contributed and not yet complained.
    pub fn verify_and_complain(
        &mut self,
        conn: &ConnSnapshot,
        env: &mut DkgEnv<'_>,
    ) -> Result<Option<Complaint>, DkgFault> {
        self.enter(Stage::Complained)?;
        let Some(me) = self.me else {
            return Ok(None);
        };
        self.verify_pending_contributions(env);
        self.begin_record();
        for idx in 0..self.members.len() {
            let state = &self.member_state[idx];
            if state.bad || !state.contributions.is_empty() {
                continue;
            }
            let who = *self.members[idx].pro_tx_hash();
            self.log("VerifyAndComplain", format!("{who} did not send any contribution"));
            self.mark_bad(idx, env.debug);
        }
        self.log("VerifyAndComplain", "verified contributions");
        self.verify_connections(conn, me);
        Ok(self.send_complaint(me, env))
    }

    /// `VerifyConnectionAndMinProtoVersions`: with PoSe on, each member but us with a
    /// [`ConnFault`](crate::dkg::conn::ConnFault) is a bad connection, one line per fault; then
    /// the members that signed too few of their recent commitments are, unless the history is
    /// unavailable.
    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:304-399
    fn verify_connections(&mut self, conn: &ConnSnapshot, me: Me) {
        const F: &str = "VerifyConnectionAndMinProtoVersions";
        if !conn.pose_enabled {
            return;
        }
        if conn.signing_history.is_none() {
            self.log_line(
                "ActiveDKGSession::VerifyConnectionAndMinProtoVersions",
                "signing history unavailable, skipping signing-history check",
            );
        }
        if let Some(history) = &conn.signing_history {
            self.warn_of_own_history(history, me);
        }
        self.begin_record();
        let mark = self.events.len();
        for idx in 0..self.members.len() {
            let who = *self.members[idx].pro_tx_hash();
            if who == me.pro_tx {
                continue;
            }
            for fault in conn.faults(&who) {
                self.member_state[idx].bad_connection = true;
                self.log(F, fault.line(&who));
            }
        }
        if let Some(history) = &conn.signing_history {
            self.vote_on_signing_history(history, me, mark);
        }
    }

    /// Tells the operator before, and once, the other members vote us bad for our own history.
    // Core: dashpay/dash#8207 src/active/dkgsession.cpp VerifyConnectionAndMinProtoVersions
    fn warn_of_own_history(&mut self, history: &SigningHistory, me: Me) {
        let height = self.base.height;
        let gathering = height - height % i32::from(self.params.dkg_interval);
        let own = history.summary(&me.pro_tx, signing_history_expiring_until(gathering));
        let (signed, valid) = (own.signed, own.valid);
        let rest = if own.voted_bad {
            "; other members vote it bad, which can lead to PoSe penalties and a ban".to_owned()
        } else if own.at_risk() {
            format!(
                ", {} unsigned since its last signed one; check its DKG participation (see \
                 `masternode status`)",
                own.recent_unsigned
            )
        } else {
            return;
        };
        self.log_line(
            "",
            format!(
                "WARNING: this masternode signed only {signed} of the {valid} recent commitments it \
                 was a valid member of{rest}"
            ),
        );
    }

    /// The members that signed too few of their recent commitments become bad connections. The
    /// line for dropped votes is a `LogPrint` of its own, so the record's lines, logged since
    /// `mark`, follow it.
    fn vote_on_signing_history(&mut self, history: &SigningHistory, me: Me, mark: usize) {
        let candidates: Vec<ProTxHash> = self
            .members
            .iter()
            .zip(&self.member_state)
            .filter(|(_, state)| !state.bad && !state.bad_connection)
            .map(|(member, _)| *member.pro_tx_hash())
            .collect();
        let min_size = usize::from(self.params.min_size);
        let votes = match history.votes(&candidates, min_size) {
            HistoryVotes::Cast(votes) => votes,
            HistoryVotes::Dropped(votes) => {
                let of = candidates.len();
                let left = of - votes;
                self.log_line(
                    "SelectSigningHistoryVotes",
                    format!(
                        "dropping {votes} signing-history votes: they would leave {left} of {of} \
                         members, below minSize {min_size}"
                    ),
                );
                self.events[mark..].rotate_right(1);
                return;
            }
        };
        for idx in 0..self.members.len() {
            let who = *self.members[idx].pro_tx_hash();
            let Some(counts) = votes.get(&who).filter(|_| who != me.pro_tx) else {
                continue;
            };
            self.member_state[idx].bad_connection = true;
            self.log(
                "VerifyConnectionAndMinProtoVersions",
                format!(
                    "{who} signed only {} of the {} recent commitments it was a valid member of",
                    counts.signed, counts.valid
                ),
            );
        }
    }

    /// `SendComplaint`: a bad member or bad connection is voted bad, and a member that is not
    /// bad and that we complain about is complained about, also when its connection is: a dealer
    /// the votes leave valid must still justify the share we could not use. `None` when there is
    /// neither.
    // Core: v24.1.0-rc.3 src/active/dkgsession.cpp:401-447
    fn send_complaint(&mut self, me: Me, env: &mut DkgEnv<'_>) -> Option<Complaint> {
        self.begin_record();
        let n = self.members.len();
        let size = usize::from(self.params.size).max(n);
        let (mut bad, mut complain_for) = (vec![false; size], vec![false; size]);
        for (i, m) in self.member_state.iter().enumerate() {
            bad[i] = m.bad || m.bad_connection;
            complain_for[i] = !m.bad && m.we_complain;
        }
        let bad_count = bad.iter().filter(|b| **b).count();
        let complaint_count = complain_for.iter().filter(|b| **b).count();
        if bad_count == 0 && complaint_count == 0 {
            return None;
        }
        self.log(
            "SendComplaint",
            format!("sending complaint. badCount={bad_count}, complaintCount={complaint_count}"),
        );
        let (t, flag) = (self.llmq_type, env.bls.scheme());
        let qc = Complaint::unsigned(t, &self.base.hash, &me.pro_tx, &bad, &complain_for, flag);
        let sig = env.key.sign(qc.sign_hash(), self.signs_legacy());
        env.debug.update_local_session_status(
            t,
            self.quorum_index,
            SessionStatusBit::SentComplaint,
        );
        Some(qc.with_sig(sig, flag))
    }

    /// `GetComplaint(hash)` (`l/dkgsession.cpp:660-667`): a recorded complaint, which DK1
    /// serves to a `getdata`.
    pub fn complaint(&self, hash: &[u8; 32]) -> Option<&Complaint> {
        self.complaints.get(hash).map(Arc::as_ref)
    }

    /// `ReceiveMessage(const CDKGComplaint&)` (`l/dkgsession.cpp:318-355`) with its preamble:
    /// each vote for a member makes the complainer one of its `badMemberVotes`, each complaint
    /// about a member one of its `complaintsFromOthers`.
    pub(crate) fn receive_complaint(
        &mut self,
        qc: Complaint,
        env: &mut DkgEnv<'_>,
    ) -> Option<DkgInv> {
        const F: &str = "ReceiveMessage";
        self.begin_record();
        let who = *qc.pro_tx_hash();
        let hash = *qc.session_hash();
        let (from, inv) = self.receive_preamble(MsgPhase::Complaint, &who, hash, env.debug)?;
        // Core: v24.0.0 src/llmq/dkgsession.cpp:735-739 CDKGSession::ReceiveMessagePreamble
        let stored = self.complaints.entry(hash).or_insert_with(|| Arc::new(qc.clone()));
        if let Some(served) = &self.served {
            served.0.complaint(&hash, stored);
        }
        let Some(from) = from else {
            return Some(inv);
        };
        let (t, qi) = (self.llmq_type, self.quorum_index);
        let me = self.me.map(|me| me.idx);
        let mut received = 0usize;
        for i in 0..self.members.len() {
            if qc.bad_member(i) {
                let m = *self.members[i].pro_tx_hash();
                self.log(F, format!("{who} voted for {m} to be bad"));
                self.member_state[i].bad_member_votes.insert(who);
                if me == Some(i) {
                    self.log(F, format!("{who} voted for us to be bad"));
                }
            }
            if qc.complain_for(i) {
                let state = &mut self.member_state[i];
                state.complaints_from_others.insert(who);
                state.someone_complain = true;
                env.debug.add_local_member_complaint(t, qi, i, from);
                if me == Some(i) {
                    self.log(F, format!("{who} complained about us"));
                }
            }
            if !self.member_state[i].complaints.is_empty() {
                received += 1;
            }
        }
        self.log(F, format!("received and relayed complaint. received={received}"));
        Some(inv)
    }
}

#[cfg(test)]
mod tests;
