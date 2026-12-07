USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPaySetWebhookEventOutcome]
    @EventID NVARCHAR(80),
    @Outcome NVARCHAR(50),
    @TransactionID UNIQUEIDENTIFIER = NULL
AS
BEGIN
    SET NOCOUNT ON;

    -- No trigger on this table, so @@ROWCOUNT is reliable here
    UPDATE dbo.QuickPayWebhookEvent
    SET Outcome = @Outcome,
        TransactionID = COALESCE(@TransactionID, TransactionID)
    WHERE EventID = @EventID;

    SELECT CAST(@@ROWCOUNT AS INT) AS AffectedRows;
END
GO
