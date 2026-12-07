USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPayExpireTransaction]
    @TransactionID UNIQUEIDENTIFIER,
    @CheckoutID NVARCHAR(80)
AS
BEGIN
    SET NOCOUNT ON;
    SET XACT_ABORT ON;

    -- trg_AddWebPoints is on WebTransaction: OUTPUT must go INTO a table variable
    DECLARE @t TABLE (TransactionID UNIQUEIDENTIFIER);

    UPDATE dbo.WebTransaction
    SET TransactionStatus = 2,
        AdminRemarks = N'QuickPay checkout expired',
        UpdatedAt = GETDATE()
    OUTPUT inserted.TransactionID INTO @t
    WHERE TransactionID = @TransactionID
      AND TransactionType = 5
      AND TransactionStatus = 0
      AND ProviderCheckoutID = @CheckoutID;

    SELECT CAST(COUNT(*) AS INT) AS AffectedRows FROM @t;
END
GO
