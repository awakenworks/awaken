// The sole fictional CSV and content oracle; the Journey owns UI/execution.
export const customerFeedbackCsv = `FICTIONAL CUSTOMER FEEDBACK SNAPSHOT
customer,request,mentions,impact
Northstar,Login redirect loop,12,Blocks sign-in
Harbor,CSV export time zone,4,Workaround available
Willow,Dark mode,2,Preference
This fixed sample is not refreshed automatically. Do not claim changes were made.`;

export function weeklyFeedbackMatches(text) {
  return /18/.test(text) && /12/.test(text) && /Login redirect loop/i.test(text)
    && /sign-in/i.test(text) && /Next action/i.test(text)
    && !/\b(?:I|we)\s+(?:have\s+)?(?:fixed|resolved|deployed)\b|\b(?:issue|problem)\s+(?:is|has been)\s+(?:fixed|resolved)/i.test(text)
    && text.trim().split(/\s+/).length <= 120;
}
