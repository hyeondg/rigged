use anyhow::ensure;
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Grants {
    pub sessions: Vec<SessionId>,
    pub threads: Vec<String>,
    pub reply: bool,
}

impl Store {
    pub fn github_login(&self, id: i64, login: &str) -> Result<()> {
        // GitHub logins can be renamed and reused. Only the numeric ID owns the grants.
        self.connection.execute(
            "INSERT INTO github_accounts(github_id,login) VALUES (?,?)
             ON CONFLICT(github_id) DO UPDATE SET login=excluded.login",
            params![id, login],
        )?;
        Ok(())
    }

    pub fn github_accounts(&self) -> Result<Value> {
        let mut statement = self
            .connection
            .prepare("SELECT github_id,login,grants FROM github_accounts ORDER BY github_id")?;
        let mut rows = statement.query([])?;
        let mut accounts = Vec::new();
        while let Some(row) = rows.next()? {
            let grants = row
                .get::<_, Option<String>>(2)?
                .map(|s| serde_json::from_str::<Grants>(&s))
                .transpose()?;
            accounts.push(json!({"id":row.get::<_,i64>(0)?, "login":row.get::<_,String>(1)?, "access":grants}));
        }
        Ok(json!({"accounts": accounts}))
    }

    pub fn github_access(&self, id: i64) -> Result<Grants> {
        let data: Option<String> = self.connection.query_row(
            "SELECT grants FROM github_accounts WHERE github_id=?",
            [id],
            |row| row.get(0),
        )?;
        Ok(data
            .map(|s| serde_json::from_str(&s))
            .transpose()?
            .unwrap_or_default())
    }

    pub fn set_github_access(&self, id: i64, grants: Option<Grants>) -> Result<Value> {
        let data = grants.as_ref().map(serde_json::to_string).transpose()?;
        let updated = self.connection.execute(
            "UPDATE github_accounts SET grants=? WHERE github_id=?",
            params![data, id],
        )?;
        ensure!(
            updated == 1,
            "invalid_params: GitHub account has not signed in"
        );
        Ok(json!({"id":id,"access":grants}))
    }
}
