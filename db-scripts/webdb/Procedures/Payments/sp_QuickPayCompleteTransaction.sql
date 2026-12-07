USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPayCompleteTransaction]
    @TransactionID UNIQUEIDENTIFIER,
    @CheckoutID NVARCHAR(80)
AS
BEGIN
    SET NOCOUNT ON;
    SET XACT_ABORT ON;

    -- trg_AddWebPoints credits WebPoints on the 0/2 -> 1 transition. If it fails it
    -- throws, the update rolls back and the caller returns 5xx so QuickPay retries.
    -- The IN (0,2) guard makes a repeat call a no-op (AffectedRows = 0).
    DECLARE @t TABLE (UserNum BIGINT);

    UPDATE dbo.WebTransaction
    SET TransactionStatus = 1,
        AdminRemarks = N'QuickPay payment verified',
        UpdatedAt = GETDATE()
    OUTPUT inserted.UserNum INTO @t
    WHERE TransactionID = @TransactionID
      AND TransactionType = 5
      AND TransactionStatus IN (0, 2)
      AND ProviderCheckoutID = @CheckoutID;

    -- UserNum is read from the row even when nothing was updated
    SELECT
        CAST((SELECT TOP 1 UserNum FROM dbo.WebTransaction WHERE TransactionID = @TransactionID) AS BIGINT) AS UserNum,
        CAST((SELECT COUNT(*) FROM @t) AS INT) AS AffectedRows;
END
GO
