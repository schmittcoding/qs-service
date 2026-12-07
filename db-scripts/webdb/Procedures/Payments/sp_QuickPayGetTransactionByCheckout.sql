USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPayGetTransactionByCheckout]
    @CheckoutID NVARCHAR(80)
AS
BEGIN
    SET NOCOUNT ON;

    SELECT
        TransactionID,
        CAST(UserNum AS BIGINT) AS UserNum,
        UserName,
        CAST(TransactionType AS SMALLINT) AS TransactionType,
        CAST(TransactionPrice AS MONEY) AS TransactionPrice,
        CAST(TransactionAmount AS MONEY) AS TransactionAmount,
        CAST(TransactionStatus AS SMALLINT) AS TransactionStatus,
        ProviderCheckoutID,
        ProviderLiveMode
    FROM dbo.WebTransaction
    WHERE ProviderCheckoutID = @CheckoutID
      AND TransactionType = 5;
END
GO
